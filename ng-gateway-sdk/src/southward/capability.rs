//! Registered observational operations with wire contracts and retained admission.

use crate::{
    bin_inspect::BinaryOsType,
    error::{DriverError, DriverResult},
};
use bytes::Bytes;
use serde::Serialize;
use std::{
    future::Future,
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Resource grant equivalent to the named scope; namespaces remain distinct.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourcePermission {
    /// Canonical host resource, e.g. CHANNEL.
    pub resource: &'static str,
    /// Canonical host operation, e.g. READ.
    pub operation: &'static str,
}

/// Static observational contract; registration never initializes an IED connection.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    /// Exact unique identifier; no aliases or wildcard dispatch.
    pub id: &'static str,
    /// Required host scope.
    pub permission_scope: &'static str,
    /// Optional equivalent resource grant.
    pub resource_permission: Option<ResourcePermission>,
    /// Supported operating systems.
    pub platforms: &'static [BinaryOsType],
    /// Pinned request JSON Schema, independent of serialized user input.
    pub request_schema: &'static str,
    /// Pinned response JSON Schema.
    pub response_schema: &'static str,
    /// Complete serialized input boundary.
    pub max_request_bytes: usize,
    /// Complete encoded response boundary.
    pub max_response_bytes: usize,
    /// Total operation lifetime, including all admission and native queues.
    pub timeout_ms: u64,
    /// Live observations require readiness; connector metadata need not.
    pub requires_ready: bool,
}
impl Definition {
    /// Validate registrations before allocating or accepting request work.
    pub fn validate(&self) -> DriverResult<()> {
        let valid_name = |value: &str, maximum: usize| {
            !value.is_empty()
                && value.len() <= maximum
                && value.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b':' | b'-' | b'_')
                })
        };
        if !valid_name(self.id, 255)
            || !valid_name(self.permission_scope, 128)
            || self.platforms.is_empty()
            || self.platforms.len() > 3
            || self
                .platforms
                .iter()
                .any(|os| matches!(os, BinaryOsType::Unknown))
            || self.platforms.iter().enumerate().any(|(index, platform)| {
                self.platforms[..index]
                    .iter()
                    .any(|previous| previous == platform)
            })
            || !(1..=1024 * 1024).contains(&self.max_request_bytes)
            || !(1..=16 * 1024 * 1024).contains(&self.max_response_bytes)
            || !(1..=300_000).contains(&self.timeout_ms)
            || self.request_schema.len() > 64 * 1024
            || self.response_schema.len() > 64 * 1024
        {
            return Err(DriverError::ConfigurationError(
                "invalid southward capability registration".into(),
            ));
        }
        for schema in [self.request_schema, self.response_schema] {
            if !serde_json::from_str::<serde_json::Value>(schema)
                .map_err(|error| {
                    DriverError::ConfigurationError(format!("invalid capability schema: {error}"))
                })?
                .is_object()
            {
                return Err(DriverError::ConfigurationError(
                    "capability schema must be an object".into(),
                ));
            }
        }
        if let Some(permission) = self.resource_permission {
            for value in [permission.resource, permission.operation] {
                if value.is_empty()
                    || value.len() > 64
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
                {
                    return Err(DriverError::ConfigurationError(
                        "invalid capability resource permission".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Real host admission follows work, uncollected replies and transport ownership.
pub trait ResponseReservation: Send + Sync + 'static {
    /// Actual reserved response bytes, fixed before invoking native code.
    fn response_limit(&self) -> usize;
}

/// Immutable observation authority; it cannot grant a protocol Write or control stage.
#[derive(Clone)]
pub struct Context {
    deadline: Instant,
    cancel: CancellationToken,
    reservation: Arc<dyn ResponseReservation>,
}
impl Context {
    /// Attach an absolute lifetime and real host response-admission owner.
    pub fn new(
        deadline: Instant,
        cancel: CancellationToken,
        reservation: Arc<dyn ResponseReservation>,
    ) -> Self {
        Self {
            deadline,
            cancel,
            reservation,
        }
    }
    /// Native queuing never renews this deadline.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    /// All native stages observe this exact cancellation signal.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
    /// Retain the same authority while native cleanup cancels only its owned work.
    pub fn child(&self) -> Self {
        Self {
            deadline: self.deadline,
            cancel: self.cancel.child_token(),
            reservation: Arc::clone(&self.reservation),
        }
    }
    /// Actual host response reservation; no request field can expand it.
    pub fn response_limit(&self) -> usize {
        self.reservation.response_limit()
    }
    /// Expired or cancelled work cannot initiate another native read.
    pub fn check(&self) -> DriverResult<()> {
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(DriverError::Timeout(Duration::ZERO));
        }
        Ok(())
    }
    /// Bound observation; the native owner retains cleanup responsibility for started work.
    pub async fn observe<T>(
        &self,
        future: impl Future<Output = DriverResult<T>>,
    ) -> DriverResult<T> {
        self.check()?;
        tokio::select! {biased;_=self.cancel.cancelled()=>Err(DriverError::ServiceUnavailable),_=tokio::time::sleep_until(self.deadline.into())=>Err(DriverError::Timeout(Duration::ZERO)),result=future=>result}
    }
    /// Enforce the native byte boundary and retain host admission through transport.
    pub fn retain(&self, reply: Reply) -> DriverResult<Reply> {
        self.check()?;
        if reply.body.len() > self.response_limit() {
            return Err(exhausted("native capability encoded response bytes"));
        }
        serde_json::from_slice::<serde::de::IgnoredAny>(&reply.body).map_err(|cause| {
            DriverError::ExecutionError(format!("invalid native capability JSON: {cause}"))
        })?;
        Ok(Reply {
            body: Bytes::from_owner(RetainedReply {
                body: reply.body,
                reservation: Arc::clone(&self.reservation),
            }),
        })
    }
    /// Count before allocation, then retain admission through the final Bytes clone.
    pub fn respond<T: Serialize>(&self, value: &T) -> DriverResult<Reply> {
        self.check()?;
        let mut counter = EncodedLength {
            used: 0,
            remaining: self.response_limit(),
        };
        serde_json::to_writer(&mut counter, value)
            .map_err(|_| exhausted("capability encoded response bytes"))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(counter.used)
            .map_err(|_| exhausted("capability response allocation"))?;
        serde_json::to_writer(
            &mut ExactOutput {
                bytes: &mut bytes,
                remaining: counter.used,
            },
            value,
        )
        .map_err(|error| DriverError::ExecutionError(error.to_string()))?;
        self.check()?;
        Ok(Reply {
            body: Bytes::from_owner(AdmittedBody {
                bytes: bytes.into_boxed_slice(),
                reservation: Arc::clone(&self.reservation),
            }),
        })
    }
}
/// Encoded typed result crossing the dynamic library boundary with admission attached.
pub struct Reply {
    /// UTF-8 JSON bytes remain inseparable from their actual admission owner.
    pub body: Bytes,
}
struct RetainedReply {
    body: Bytes,
    reservation: Arc<dyn ResponseReservation>,
}
impl AsRef<[u8]> for RetainedReply {
    fn as_ref(&self) -> &[u8] {
        debug_assert!(self.body.len() <= self.reservation.response_limit());
        &self.body
    }
}
struct AdmittedBody {
    bytes: Box<[u8]>,
    reservation: Arc<dyn ResponseReservation>,
}
impl AsRef<[u8]> for AdmittedBody {
    fn as_ref(&self) -> &[u8] {
        debug_assert!(self.bytes.len() <= self.reservation.response_limit());
        &self.bytes
    }
}
struct EncodedLength {
    used: usize,
    remaining: usize,
}
struct ExactOutput<'a> {
    bytes: &'a mut Vec<u8>,
    remaining: usize,
}
impl Write for ExactOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("capability serialization changed after counting"))?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| io::Error::other("capability response exceeds admission"))?;
        self.used += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn exhausted(resource: &str) -> DriverError {
    DriverError::ResourceExhausted {
        resource: resource.into(),
    }
}

#[cfg(test)]
mod tests;
