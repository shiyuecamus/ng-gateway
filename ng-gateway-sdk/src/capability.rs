//! Registered observational operations with wire contracts and retained admission.

use crate::bin_inspect::BinaryOsType;
use bytes::Bytes;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    cancellation::{Authority, Cancellation, CancellationError},
};
use serde::Serialize;
use std::{
    future::Future,
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};

/// Original observation failure shared by driver, plugin and host adapters.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A static registration is malformed or unsupported.
    #[error("Capability configuration: {0}")]
    ConfigurationError(String),
    /// Encoded output is invalid or changed during bounded serialization.
    #[error("Capability execution: {0}")]
    ExecutionError(String),
    /// Cancellation or shutdown revoked this exact observation.
    #[error("Capability observation is unavailable")]
    ServiceUnavailable,
    /// The original absolute lifetime expired.
    #[error("Capability observation timed out")]
    Timeout(Duration),
    /// The original host allocation domain refused work before allocation.
    #[error("Capability resource exhausted: {resource}")]
    ResourceExhausted {
        /// Fixed, secret-free resource diagnostic.
        resource: &'static str,
    },
}

impl From<CancellationError> for Error {
    fn from(error: CancellationError) -> Self {
        match error {
            CancellationError::Capacity => exhausted("capability cancellation storage"),
            CancellationError::NestedRequest
            | CancellationError::NestedScope
            | CancellationError::InvalidWorkParent => Self::ConfigurationError(error.to_string()),
        }
    }
}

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
    pub fn validate(&self) -> Result<(), Error> {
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
            return Err(Error::ConfigurationError(
                "invalid capability registration".into(),
            ));
        }
        for schema in [self.request_schema, self.response_schema] {
            if !serde_json::from_str::<serde_json::Value>(schema)
                .map_err(|error| {
                    Error::ConfigurationError(format!("invalid capability schema: {error}"))
                })?
                .is_object()
            {
                return Err(Error::ConfigurationError(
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
                    return Err(Error::ConfigurationError(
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
    /// Original aggregate host domain, shared by native work and final response backing.
    fn allocation_budget(&self) -> &ByteBudget;
    /// Transfer already admitted response credit before allocating actual output backing.
    fn reserve_response(&self, bytes: usize) -> Result<ByteLease, Error>;
}

/// Immutable observation authority; it cannot grant a protocol Write or control stage.
#[derive(Clone)]
pub struct Context {
    deadline: Instant,
    cancel: Cancellation,
    reservation: Arc<dyn ResponseReservation>,
}
impl Context {
    /// Admit an operation signal in the original response domain before publication.
    /// The supplied process/session authority is never cancelled by this context.
    pub fn new(
        deadline: Instant,
        cancel: Authority,
        reservation: Arc<dyn ResponseReservation>,
    ) -> Result<Self, Error> {
        let cancel =
            Cancellation::scope(Some(cancel.into()), reservation.allocation_budget().clone())?;
        Ok(Self {
            deadline,
            cancel,
            reservation,
        })
    }
    /// Native queuing never renews this deadline.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    /// All native stages observe this exact cancellation signal.
    pub fn cancellation(&self) -> &Cancellation {
        &self.cancel
    }
    /// Retain the same authority while native cleanup cancels only its owned work.
    pub fn child(&self) -> Result<Self, Error> {
        Ok(Self {
            deadline: self.deadline,
            cancel: self.cancel.work()?,
            reservation: Arc::clone(&self.reservation),
        })
    }
    /// Actual host response reservation; no request field can expand it.
    pub fn response_limit(&self) -> usize {
        self.reservation.response_limit()
    }
    /// Borrow the actual host domain; native stages must not mint an independent pool.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.reservation.allocation_budget()
    }
    /// Expired or cancelled work cannot initiate another native read.
    pub fn check(&self) -> Result<(), Error> {
        if self.cancel.is_cancelled() {
            return Err(Error::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::Timeout(Duration::ZERO));
        }
        Ok(())
    }
    /// Bound observation; the native owner retains cleanup responsibility for started work.
    pub async fn observe<T, E: From<Error>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        self.check().map_err(E::from)?;
        tokio::select! { biased;
            _ = self.cancel.cancelled() => Err(E::from(Error::ServiceUnavailable)),
            _ = tokio::time::sleep_until(self.deadline.into()) => Err(E::from(Error::Timeout(Duration::ZERO))),
            result = future => {
                if result.is_ok() { self.check().map_err(E::from)?; }
                result
            },
        }
    }
    /// Accept only a reply from this exact invocation and its original admission owner.
    pub fn retain(&self, reply: Reply) -> Result<Reply, Error> {
        self.check()?;
        if !Arc::ptr_eq(&self.reservation, &reply.reservation) {
            return Err(Error::ConfigurationError(
                "foreign capability reply origin".into(),
            ));
        }
        if reply.body.len() > self.response_limit() {
            return Err(exhausted("native capability encoded response bytes"));
        }
        serde_json::from_slice::<serde::de::IgnoredAny>(&reply.body).map_err(|cause| {
            Error::ExecutionError(format!("invalid native capability JSON: {cause}"))
        })?;
        Ok(reply)
    }
    /// Count before allocation, then retain admission through the final Bytes clone.
    pub fn respond<T: Serialize + ?Sized>(&self, value: &T) -> Result<Reply, Error> {
        self.check()?;
        let mut counter = EncodedLength {
            used: 0,
            remaining: self.response_limit(),
        };
        serde_json::to_writer(&mut counter, value)
            .map_err(|_| exhausted("capability encoded response bytes"))?;
        let lease = self.reservation.reserve_response(counter.used)?;
        let mut admitted = AdmittedBody {
            bytes: Vec::new(),
            _lease: lease,
            _reservation: Arc::clone(&self.reservation),
            response_limit: self.reservation.response_limit(),
        };
        admitted
            .bytes
            .try_reserve_exact(counter.used)
            .map_err(|_| exhausted("capability response allocation"))?;
        if admitted.bytes.capacity() != counter.used {
            return Err(exhausted("capability response backing capacity"));
        }
        serde_json::to_writer(
            &mut ExactOutput {
                bytes: &mut admitted.bytes,
                remaining: counter.used,
            },
            value,
        )
        .map_err(|error| Error::ExecutionError(error.to_string()))?;
        self.check()?;
        Ok(Reply {
            body: Bytes::from_owner(admitted),
            reservation: Arc::clone(&self.reservation),
        })
    }
}
/// Encoded result can only be constructed by its admitted invocation context.
pub struct Reply {
    body: Bytes,
    reservation: Arc<dyn ResponseReservation>,
}
impl AsRef<[u8]> for Reply {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}
impl From<Reply> for Bytes {
    fn from(reply: Reply) -> Self {
        reply.body
    }
}
struct AdmittedBody {
    bytes: Vec<u8>,
    _lease: ByteLease,
    _reservation: Arc<dyn ResponseReservation>,
    response_limit: usize,
}
impl AsRef<[u8]> for AdmittedBody {
    fn as_ref(&self) -> &[u8] {
        debug_assert!(self.bytes.len() <= self.response_limit);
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
fn exhausted(resource: &'static str) -> Error {
    Error::ResourceExhausted { resource }
}

#[cfg(test)]
#[path = "../tests/unit/capability/mod.rs"]
mod tests;
