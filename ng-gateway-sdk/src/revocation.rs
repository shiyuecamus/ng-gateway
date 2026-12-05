//! Host-owned, durable revocation knowledge shared across native connector generations.

use crate::error::{DriverError, DriverResult};
use async_trait::async_trait;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// RFC 5280 unsigned CRL number, preserving all 20 octets without heap sharing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CrlNumber([u8; 20]);

impl From<[u8; 20]> for CrlNumber {
    fn from(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }
}

impl From<CrlNumber> for [u8; 20] {
    fn from(number: CrlNumber) -> Self {
        number.0
    }
}

impl TryFrom<&[u8]> for CrlNumber {
    type Error = DriverError;
    fn try_from(bytes: &[u8]) -> DriverResult<Self> {
        if bytes.is_empty() || bytes.len() > 20 || (bytes.len() > 1 && bytes[0] == 0) {
            return Err(DriverError::ValidationError(
                "noncanonical or oversized unsigned CRL number".into(),
            ));
        }
        let mut value = [0; 20];
        value[20 - bytes.len()..].copy_from_slice(bytes);
        Ok(Self(value))
    }
}

impl Display for CrlNumber {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl FromStr for CrlNumber {
    type Err = DriverError;
    fn from_str(value: &str) -> DriverResult<Self> {
        if value.len() != 40
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DriverError::ValidationError(
                "persisted CRL number must be 40 lowercase hexadecimal characters".into(),
            ));
        }
        let mut bytes = [0; 20];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&value[2 * index..2 * index + 2], 16).map_err(|_| {
                DriverError::ValidationError("persisted CRL number is invalid".into())
            })?;
        }
        Ok(Self(bytes))
    }
}

/// Cryptographically verified complete-CRL facts; native code authenticates original DER.
/// HTTP cannot submit this contract. Scope includes issuer key, issuer name and exact coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrlGeneration {
    /// Domain-separated SHA-256 of authenticated issuer identity and complete CRL scope.
    pub scope: [u8; 32],
    /// Full unsigned generation; a topology replacement never resets its floor.
    pub number: CrlNumber,
    /// SHA-256 of the complete original signed DER, distinct from a source PEM hash.
    pub fingerprint: [u8; 32],
    /// Signed thisUpdate in Unix seconds; source telemetry time is unrelated.
    pub this_update: i64,
    /// Signed exclusive nextUpdate in Unix seconds.
    pub next_update: i64,
}

impl CrlGeneration {
    /// Reject expired/future evidence before it can change durable security knowledge.
    pub fn validate(&self, now: i64) -> DriverResult<()> {
        if self.this_update > now || now >= self.next_update || self.this_update >= self.next_update
        {
            return Err(DriverError::ValidationError(
                "CRL generation is not currently valid".into(),
            ));
        }
        Ok(())
    }
}

/// One absolute admission authority, retained by host work after a native waiter disappears.
#[derive(Clone)]
pub struct Context {
    /// Caller observation must not renew this deadline while queued or crossing runtimes.
    pub deadline: Instant,
    /// Cancellation stops observation; a started host transaction remains owned through completion.
    pub cancel: CancellationToken,
}

impl Context {
    /// Create a local authority for work presented with this exact deadline.
    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            cancel: CancellationToken::new(),
        }
    }
}

/// A host-owned floor survives replacement, restart and unrelated association failure.
#[async_trait]
pub trait Authority: Send + Sync + 'static {
    /// Compare authenticated evidence with committed floors without publishing new knowledge.
    /// A preview may inspect a newer generation, but cannot revoke an active association.
    fn check(&self, generations: &[CrlGeneration]) -> DriverResult<()>;
    /// Atomically admit a complete verified generation set or reject every member.
    /// Repeated current evidence checks the persisted floor without changing it.
    async fn admit(&self, generations: Vec<CrlGeneration>, context: Context) -> DriverResult<()>;
}

/// Offline/non-host contexts cannot silently authorize production TLS revocation knowledge.
pub struct Unavailable;
#[async_trait]
impl Authority for Unavailable {
    fn check(&self, _: &[CrlGeneration]) -> DriverResult<()> {
        Err(DriverError::ServiceUnavailable)
    }
    async fn admit(&self, _: Vec<CrlGeneration>, _: Context) -> DriverResult<()> {
        Err(DriverError::ServiceUnavailable)
    }
}
