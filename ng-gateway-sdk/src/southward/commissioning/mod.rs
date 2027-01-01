//! Restricted, host-admitted device engineering outside normal acquisition.
//! Only an isolated target has a network address. A passive session cannot
//! request a read, subscription, interrogation, device write or method call.

pub mod directory;
pub mod observation;

use crate::{
    admission::ByteBudget,
    cancellation::Authority,
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    installation::InstallationRoot,
    revocation::Authority as RevocationAuthority,
    southward::{RuntimeChannel, RuntimeDevice, RuntimePoint},
};
use async_trait::async_trait;
use ng_gateway_models::commissioning::{Coverage, Entry, Protocol};
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// An OPC UA Method is callable only on its owning object. Length prefixes avoid
/// conflating identifiers that contain a colon or another typed identifier.
pub fn opcua_method_identity(server: &str, object: &str, method: &str) -> String {
    let mut hash = Sha256::new();
    for part in [server, object, method] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    format!("method:{}", hex::encode(hash.finalize()))
}

/// Closed capability set. Unknown bits are rejected on both sides of the ABI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Features(u64);

impl Features {
    /// A driver without a reviewed engineering flow.
    pub const NONE: Self = Self(0);
    /// Existing traffic only.
    pub const OBSERVE: Self = Self(1);
    /// An isolated protocol handshake.
    pub const CONNECT: Self = Self(2);
    /// Discover the offered protocol services at the selected target.
    pub const SERVICES: Self = Self(4);
    /// Navigate a native model in an isolated association.
    pub const DIRECTORY: Self = Self(8);
    /// Explicit station interrogation on an isolated association.
    pub const INTERROGATE: Self = Self(16);
    /// Support for native method metadata on a selected object.
    pub const METHODS: Self = Self(32);
    /// A validated, additive local read projection can retain the connection.
    pub const EXTEND_READS: Self = Self(64);

    /// Isolated MMS model capture orchestrated by the host.
    pub const MMS: Self = Self(128);

    /// Compose only reviewed features.
    pub const fn with(self, feature: Self) -> Self {
        Self(self.0 | feature.0)
    }
    /// Check availability before creation or command admission.
    pub const fn contains(self, feature: Self) -> bool {
        self.0 & feature.0 == feature.0
    }
}

impl From<Features> for u64 {
    fn from(value: Features) -> Self {
        value.0
    }
}

impl TryFrom<u64> for Features {
    type Error = DriverError;

    fn try_from(bits: u64) -> DriverResult<Self> {
        let flags = Self(bits);
        if bits & !255 != 0
            || flags.contains(Self::MMS) && !flags.contains(Self::SERVICES)
            || bits & !(Self::OBSERVE.0 | Self::EXTEND_READS.0) != 0
                && !flags.contains(Self::CONNECT)
            || flags.contains(Self::METHODS) && !flags.contains(Self::DIRECTORY)
        {
            return Err(DriverError::ConfigurationError(
                "unsupported commissioning feature combination".into(),
            ));
        }
        Ok(flags)
    }
}

/// A formal read-only addition. It is never a discovery session command.
pub struct ReadExtension<'a> {
    /// Existing physical connection, independent of the new topology generation.
    pub expected: IngressGeneration,
    /// Same installed connection and protocol profile.
    pub channel: &'a dyn RuntimeChannel,
    /// Complete final device set.
    pub devices: &'a [Arc<dyn RuntimeDevice>],
    /// Complete final point set for each installed device.
    pub points: &'a HashMap<i32, Vec<Arc<dyn RuntimePoint>>>,
    /// The same model category that funded the initial protocol index.
    pub model_budget: &'a ByteBudget,
}

/// Resource and directory bounds fixed by the host for the lifetime of a job.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Maximum items in an encoded response page.
    pub page: u32,
    /// Cumulative unique candidate ceiling.
    pub items: u32,
    /// Upper bound on retained data in this particular job.
    pub bytes: u32,
    /// Maximum number of pages or native directory work units.
    pub work: u32,
}

impl Limits {
    /// Keep all dimensions independent, including for a third-party caller.
    pub fn validate(self) -> DriverResult<()> {
        if !(1..=1024).contains(&self.page)
            || !(1..=1_000_000).contains(&self.items)
            || !(4096..=1_073_741_824).contains(&self.bytes)
            || !(1..=1_000_000).contains(&self.work)
        {
            return Err(DriverError::ConfigurationError(
                "invalid engineering limits".into(),
            ));
        }
        Ok(())
    }
}

/// This target is constructed by the installed host from deployment policy only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsolatedTarget {
    /// Selected protocol.
    pub protocol: Protocol,
    /// Host-authorized concrete endpoint, never a subnet.
    pub endpoint: SocketAddr,
    /// Locally bound address on an isolated network interface.
    pub source_ip: IpAddr,
    /// Trusted network interface name, revalidated by the host.
    pub interface: String,
    /// Interface index observed at admission.
    pub interface_index: u32,
    /// Stable draft identity for scoped material, never a fake channel number.
    pub draft_id: Uuid,
    /// Exact host proposal used by the isolated association.
    pub draft_revision: u64,
    /// Non-secret protocol configuration from the validated draft.
    pub config: Value,
    /// Original host limits.
    pub limits: Limits,
}

/// Installed association identity. No transport, authentication or query options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationScope {
    /// Exact existing production channel.
    pub channel_id: i32,
    /// Configuration revision accepted by the host at registration.
    pub revision: u64,
    /// Optional native device or station restriction.
    pub device: Option<String>,
    /// Host-side window duration measured from the first admitted operation.
    pub duration_ms: u32,
    /// Original host limits.
    pub limits: Limits,
}

/// No automatic fallback from the passive variant to the active variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "mode",
    content = "target",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Setup {
    /// No runtime device need exist.
    Isolated(IsolatedTarget),
    /// Requires an actual installed instance from the same image.
    Live(ObservationScope),
}

/// MMS discovery services. This is a host protocol, never a generic capability or web request.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MmsService {
    /// GetNameList, scoped to domains or one selected domain.
    Directory,
    /// GetVariableAccessAttributes, never Read for CO.
    VariableType,
    /// GetNamedTypeAttributes.
    NamedType,
    /// GetNamedVariableListAttributes.
    Members,
    /// Restricted EX, CF and exact logical hierarchy reads.
    Metadata,
    /// Inspect one complete RP or BR block without acquiring it.
    Report,
}

/// An explicit operation has a finite, protocol-specific effect.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Start a previously dormant restricted connection or attach a passive window.
    Open,
    /// Discover services on this one authorized peer, never contact returned alternatives.
    Services,
    /// Resolve the selected native root and its immediate children.
    Browse {
        /// Stable node identity or explicit driver root.
        parent: String,
    },
    /// Interrogate a known IEC 104 common address. Counter values are read only.
    Interrogate {
        /// A non-broadcast, reviewed station address.
        ca: u16,
        /// General qualifier or counter group.
        qualifier: u8,
        /// Read integrated totals, without freeze or reset.
        counter: bool,
    },
    /// A single host-issued MMS request in the immutable acquisition sequence.
    Mms {
        /// Reviewed MMS operation.
        service: MmsService,
        /// Exact typed JSON for the chosen operation, validated by the MMS driver.
        request: String,
    },
    /// Continue a directory or drain a previously observed local batch.
    Next,
    /// Freeze an observation boundary and retain any last pages for draining.
    Stop,
    /// Close all current protocol resources, including retained continuations.
    Close,
}

/// Driver results cross the ABI only as a bounded encoded page.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    /// Exact generation-stamped response, exclusive to a host-issued MMS capture command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mms: Option<Box<RawValue>>,
    /// Owned declarations or observations, always outside production ingress.
    pub entries: Vec<Entry>,
    /// Another page is immediately available under the same operation.
    pub more: bool,
    /// Actual coverage at the reported boundary.
    pub coverage: Coverage,
    /// Protocol handshake or interrogation state, never an assumption of full coverage.
    pub stage: String,
}

/// A single call never extends its original deadline. Cancellation is shared with the issuer.
#[derive(Clone)]
pub struct Context {
    /// Issuer-assigned operation scope. An isolated session owns a distinct generation.
    pub generation: u64,
    /// Read-only comparison during isolated TLS preparation. No durable admission is supplied.
    pub revocations: Option<Arc<dyn RevocationAuthority>>,
    /// Absolute deadline reconstructed conservatively in the receiving runtime.
    pub deadline: Instant,
    /// Host cancellation for this command.
    pub cancel: Authority,
    /// Real receiving allocation domain.
    pub budget: ByteBudget,
    /// Binding of the installed factory. A draft never owns the production trust list.
    pub installation: InstallationRoot,
    /// Upper bound on the actual serialized reply bytes.
    pub response_bytes: usize,
}

impl Context {
    /// Recheck before every admission that could result in external work.
    pub fn remaining(&self) -> DriverResult<Duration> {
        if self.cancel.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|value| !value.is_zero())
            .ok_or(DriverError::Timeout(Duration::ZERO))
    }
}

/// The issuer owns every protocol allocation for the entire live interval.
/// Construction is synchronous and side-effect free. The host serializes commands
/// and retires the instance only after the terminal Close operation returns.
#[async_trait]
pub trait Session: Send + Sync + 'static {
    /// Execute one typed, deadline-bound unit. No command may install production state.
    async fn execute(&self, command: Command, context: Context) -> DriverResult<Page>;
}
