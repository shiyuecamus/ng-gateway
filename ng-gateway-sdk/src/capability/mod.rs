//! Registered observational operations with wire contracts and retained admission.

use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    cancellation::{Authority, Cancellation, CancellationError},
    ffi::capability_response::{NativeResponse, NativeResponseLease},
};
use serde_json::Value;
use tokio::time;

use bytes::Bytes;
use ng_gateway_error::capability::CapabilityError;
use ng_gateway_models::artifact_platform::BinaryOsType;
use serde::{de::IgnoredAny, Serialize};
use std::{
    future::Future,
    io::{Error as IoError, Result as StdResult, Write},
    ops::Deref,
    sync::Arc,
    time::{Duration, Instant},
};

fn cancellation_error(error: CancellationError) -> CapabilityError {
    match error {
        CancellationError::Capacity => exhausted("capability cancellation storage"),
        CancellationError::NestedRequest
        | CancellationError::NestedScope
        | CancellationError::InvalidWorkParent => {
            CapabilityError::ConfigurationError(error.to_string())
        }
    }
}

/// Resource grant equivalent to the named scope; namespaces remain distinct.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourcePermission<Text = &'static str> {
    /// Canonical host resource, e.g. CHANNEL.
    pub resource: Text,
    /// Canonical host operation, e.g. READ.
    pub operation: Text,
}

/// An observational contract published by a factory before a protocol connection exists.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition<Text = &'static str, Platforms = &'static [BinaryOsType]> {
    /// Exact unique identifier; no aliases or wildcard dispatch.
    pub id: Text,
    /// Required host scope.
    pub permission_scope: Text,
    /// Optional equivalent resource grant.
    pub resource_permission: Option<ResourcePermission<Text>>,
    /// Supported operating systems.
    pub platforms: Platforms,
    /// Pinned request JSON Schema, independent of serialized user input.
    pub request_schema: Text,
    /// Pinned response JSON Schema.
    pub response_schema: Text,
    /// Complete serialized input boundary.
    pub max_request_bytes: usize,
    /// Complete encoded response boundary.
    pub max_response_bytes: usize,
    /// Total operation lifetime, including all admission and native queues.
    pub timeout_ms: u64,
    /// Live observations require readiness; connector metadata need not.
    pub requires_ready: bool,
}
impl<Text, Platforms> Definition<Text, Platforms>
where
    Text: Deref<Target = str>,
    Platforms: AsRef<[BinaryOsType]>,
{
    /// Borrow owned host definitions and local static definitions through the same contract.
    pub fn borrowed(&self) -> Definition<&str, &[BinaryOsType]> {
        Definition {
            id: &self.id,
            permission_scope: &self.permission_scope,
            resource_permission: self.resource_permission.as_ref().map(|permission| {
                ResourcePermission {
                    resource: &*permission.resource,
                    operation: &*permission.operation,
                }
            }),
            platforms: self.platforms.as_ref(),
            request_schema: &self.request_schema,
            response_schema: &self.response_schema,
            max_request_bytes: self.max_request_bytes,
            max_response_bytes: self.max_response_bytes,
            timeout_ms: self.timeout_ms,
            requires_ready: self.requires_ready,
        }
    }

    /// Validate registrations before allocating or accepting request work.
    pub fn validate(&self) -> Result<(), CapabilityError> {
        let definition = self.borrowed();
        let valid_name = |value: &str, maximum: usize| {
            !value.is_empty()
                && value.len() <= maximum
                && value.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b':' | b'-' | b'_')
                })
        };
        if !valid_name(definition.id, 255)
            || !valid_name(definition.permission_scope, 128)
            || definition.platforms.is_empty()
            || definition.platforms.len() > 3
            || definition
                .platforms
                .iter()
                .any(|os| matches!(os, BinaryOsType::Unknown))
            || definition
                .platforms
                .iter()
                .enumerate()
                .any(|(index, platform)| {
                    definition.platforms[..index]
                        .iter()
                        .any(|previous| previous == platform)
                })
            || !(1..=1024 * 1024).contains(&definition.max_request_bytes)
            || !(1..=16 * 1024 * 1024).contains(&definition.max_response_bytes)
            || !(1..=300_000).contains(&definition.timeout_ms)
            || definition.request_schema.len() > 64 * 1024
            || definition.response_schema.len() > 64 * 1024
        {
            return Err(CapabilityError::ConfigurationError(
                "invalid capability registration".into(),
            ));
        }
        for schema in [definition.request_schema, definition.response_schema] {
            if !serde_json::from_str::<Value>(schema)
                .map_err(|error| {
                    CapabilityError::ConfigurationError(format!(
                        "invalid capability schema: {error}"
                    ))
                })?
                .is_object()
            {
                return Err(CapabilityError::ConfigurationError(
                    "capability schema must be an object".into(),
                ));
            }
        }
        if let Some(permission) = definition.resource_permission {
            for value in [permission.resource, permission.operation] {
                if value.is_empty()
                    || value.len() > 64
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
                {
                    return Err(CapabilityError::ConfigurationError(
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
    fn reserve_response(&self, bytes: usize) -> Result<ByteLease, CapabilityError>;
}

#[derive(Clone)]
enum ResponseAuthority {
    Local(Arc<dyn ResponseReservation>),
    Native(Shared<NativeResponse>),
}

enum ResponseCredit {
    Local { _owner: ByteLease },
    Native { _owner: NativeResponseLease },
}

impl ResponseAuthority {
    fn response_limit(&self) -> usize {
        match self {
            Self::Local(original) => original.response_limit(),
            Self::Native(original) => original.response_limit(),
        }
    }

    fn allocation_budget(&self) -> &ByteBudget {
        match self {
            Self::Local(original) => original.allocation_budget(),
            Self::Native(original) => original.allocation_budget(),
        }
    }

    fn reserve(&self, bytes: usize) -> Result<ResponseCredit, CapabilityError> {
        match self {
            Self::Local(original) => original
                .reserve_response(bytes)
                .map(|owner| ResponseCredit::Local { _owner: owner }),
            Self::Native(original) => original
                .reserve_response(bytes)
                .map(|owner| ResponseCredit::Native { _owner: owner }),
        }
    }

    fn same_origin(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(left), Self::Local(right)) => Arc::ptr_eq(left, right),
            (Self::Native(left), Self::Native(right)) => Shared::ptr_eq(left, right),
            _ => false,
        }
    }
}

/// Immutable observation authority; it cannot grant a protocol Write or control stage.
#[derive(Clone)]
pub struct Context {
    deadline: Instant,
    cancel: Cancellation,
    reservation: ResponseAuthority,
}
impl Context {
    /// Admit an operation signal in the original response domain before publication.
    /// The supplied process/session authority is never cancelled by this context.
    pub fn new(
        deadline: Instant,
        cancel: Authority,
        reservation: Arc<dyn ResponseReservation>,
    ) -> Result<Self, CapabilityError> {
        Self::capture(deadline, cancel, ResponseAuthority::Local(reservation))
    }

    pub(crate) fn from_native(
        deadline: Instant,
        cancel: Authority,
        reservation: Shared<NativeResponse>,
    ) -> Result<Self, CapabilityError> {
        Self::capture(deadline, cancel, ResponseAuthority::Native(reservation))
    }

    fn capture(
        deadline: Instant,
        cancel: Authority,
        reservation: ResponseAuthority,
    ) -> Result<Self, CapabilityError> {
        let cancel =
            Cancellation::scope(Some(cancel.into()), reservation.allocation_budget().clone())
                .map_err(cancellation_error)?;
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
    pub fn child(&self) -> Result<Self, CapabilityError> {
        Ok(Self {
            deadline: self.deadline,
            cancel: self.cancel.work().map_err(cancellation_error)?,
            reservation: self.reservation.clone(),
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
    /// Lend this host-installed scope's original response quota to a retained native invocation.
    #[doc(hidden)]
    pub fn reserve_host_response(&self, bytes: usize) -> Result<ByteLease, CapabilityError> {
        self.check()?;
        let ResponseAuthority::Local(original) = &self.reservation else {
            return Err(CapabilityError::ConfigurationError(
                "capability response authority is already delegated".into(),
            ));
        };
        original.reserve_response(bytes)
    }
    /// Expired or cancelled work cannot initiate another native read.
    pub fn check(&self) -> Result<(), CapabilityError> {
        if self.cancel.is_cancelled() {
            return Err(CapabilityError::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(CapabilityError::Timeout(Duration::ZERO));
        }
        Ok(())
    }
    /// Bound observation; the native owner retains cleanup responsibility for started work.
    pub async fn observe<T, E: From<CapabilityError>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        self.check().map_err(E::from)?;
        tokio::select! { biased;
            _ = self.cancel.cancelled() => Err(E::from(CapabilityError::ServiceUnavailable)),
            _ = time::sleep_until(self.deadline.into()) => Err(E::from(CapabilityError::Timeout(Duration::ZERO))),
            result = future => {
                if result.is_ok() { self.check().map_err(E::from)?; }
                result
            },
        }
    }
    /// Accept only a reply from this exact invocation and its original admission owner.
    pub fn retain(&self, reply: Reply) -> Result<Reply, CapabilityError> {
        self.check()?;
        if !self.reservation.same_origin(&reply.reservation) {
            return Err(CapabilityError::ConfigurationError(
                "foreign capability reply origin".into(),
            ));
        }
        if reply.body.len() > self.response_limit() {
            return Err(exhausted("native capability encoded response bytes"));
        }
        serde_json::from_slice::<IgnoredAny>(&reply.body).map_err(|cause| {
            CapabilityError::ExecutionError(format!("invalid native capability JSON: {cause}"))
        })?;
        Ok(reply)
    }
    /// Keep already admitted native bytes under the original host's exact capability scope.
    ///
    /// # Safety
    /// The body owns the original foreign reply leased from this host capability.
    #[doc(hidden)]
    pub unsafe fn accept_native_body(&self, body: Bytes) -> Result<Reply, CapabilityError> {
        self.retain(Reply {
            body,
            reservation: self.reservation.clone(),
        })
    }
    /// Count before allocation, then retain admission through the final Bytes clone.
    pub fn respond<T: Serialize + ?Sized>(&self, value: &T) -> Result<Reply, CapabilityError> {
        self.check()?;
        let mut counter = EncodedLength {
            used: 0,
            remaining: self.response_limit(),
        };
        serde_json::to_writer(&mut counter, value)
            .map_err(|_| exhausted("capability encoded response bytes"))?;
        let lease = self.reservation.reserve(counter.used)?;
        let mut admitted = AdmittedBody {
            bytes: Vec::new(),
            _lease: lease,
            _reservation: self.reservation.clone(),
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
        .map_err(|error| CapabilityError::ExecutionError(error.to_string()))?;
        self.check()?;
        Ok(Reply {
            body: Bytes::from_owner(admitted),
            reservation: self.reservation.clone(),
        })
    }
}
/// Encoded result can only be constructed by its admitted invocation context.
pub struct Reply {
    body: Bytes,
    reservation: ResponseAuthority,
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
    _lease: ResponseCredit,
    _reservation: ResponseAuthority,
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
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| IoError::other("capability serialization changed after counting"))?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
impl Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| IoError::other("capability response exceeds admission"))?;
        self.used += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}
fn exhausted(resource: &'static str) -> CapabilityError {
    CapabilityError::ResourceExhausted { resource }
}

#[cfg(test)]
#[path = "../../tests/unit/capability.rs"]
mod tests;
