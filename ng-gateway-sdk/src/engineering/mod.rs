//! Host-issued immutable engineering inputs across the native preparation boundary.

pub mod declarations;
pub mod model_input;
pub mod namespaces;

use crate::{
    admission::ByteLease,
    allocation::{BackingOwner, Shared},
    engineering::{declarations::IedContract, model_input::ModelInput},
    error::{DriverError, DriverResult},
    ffi::client::HostObject,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use downcast_rs::{impl_downcast, DowncastSync};
use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Exact SHA-256 content identity, copied by value across host and native owners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetDigest([u8; 32]);

/// Noncanonical textual content identities are rejected before any source lookup.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("asset digest must be 64 lowercase hexadecimal digits")]
pub struct DigestError;

impl From<[u8; 32]> for AssetDigest {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}
impl From<AssetDigest> for [u8; 32] {
    fn from(value: AssetDigest) -> Self {
        value.0
    }
}
impl Display for AssetDigest {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        for byte in self.0 {
            write!(output, "{byte:02x}")?;
        }
        Ok(())
    }
}
impl FromStr for AssetDigest {
    type Err = DigestError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DigestError);
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16)
                .map_err(|_| DigestError)?;
        }
        Ok(Self(bytes))
    }
}
impl Serialize for AssetDigest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for AssetDigest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

/// Compact evidence pins complete documentary snapshot bytes in the immutable MMS capture original.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum CapturedDeclarationProvenance {
    /// No same-revision documentary snapshot is recorded; no device edition is inferred.
    Unrecorded {},
    /// The complete snapshot must be read and verified before any profile qualification.
    Published { snapshot_digest: AssetDigest },
}

/// The durable host assigns source roles; native code cannot promote opaque document bytes.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum NsdRole {
    /// Original data namespace definitions.
    Data,
    /// Original service namespace definitions.
    Service,
    /// Original versioned applicability references.
    Applicability,
}

/// Role-specific original NSD provenance; application versions cannot become namespace years.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "role",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum NsdIdentity {
    /// Only data namespaces establish namespace purpose.
    Data {
        namespace: String,
        namespace_type: Option<String>,
        version: u16,
        revision: char,
        release: u8,
        publication_stage: String,
    },
    /// A service component owns namespace coordinates, not data namespace purpose.
    Service {
        namespace: String,
        version: u16,
        revision: char,
        release: u8,
        publication_stage: String,
    },
    /// This file's version and definition date identify no namespace or protocol edition.
    Applicability { version: u32, date: String },
}

impl NsdIdentity {
    /// Exact original role, suitable for typed replay rather than content sniffing.
    pub const fn role(&self) -> NsdRole {
        match self {
            Self::Data { .. } => NsdRole::Data,
            Self::Service { .. } => NsdRole::Service,
            Self::Applicability { .. } => NsdRole::Applicability,
        }
    }

    /// Deny corrupted bounded metadata before source/native lookup. Original graph checks follow.
    pub fn validate(&self, schema: &str) -> DriverResult<()> {
        if !matches!(schema, "2016" | "2017B5" | "2017B6") {
            return Err(DriverError::ValidationError(
                "unsupported NSD schema provenance".into(),
            ));
        }
        let valid = match self {
            Self::Data { namespace_type, .. } => matches!(
                (schema, namespace_type.as_deref()),
                ("2016", None)
                    | (
                        "2017B5" | "2017B6",
                        Some("basic" | "domain" | "transitional" | "product" | "private")
                    )
            ),
            Self::Service { .. } => true,
            Self::Applicability { date, .. } => {
                !date.is_empty() && date.len() <= 128 && date.is_ascii()
            }
        };
        let component = match self {
            Self::Data {
                namespace,
                version,
                revision,
                release,
                publication_stage,
                ..
            }
            | Self::Service {
                namespace,
                version,
                revision,
                release,
                publication_stage,
            } => Some((namespace, version, revision, release, publication_stage)),
            Self::Applicability { .. } => None,
        };
        let valid = valid
            && component.is_none_or(|(namespace, version, revision, release, stage)| {
                !namespace.is_empty()
                    && namespace.len() <= 255
                    && namespace.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
                    && (2002..=2099).contains(version)
                    && revision.is_ascii_uppercase()
                    && *release > 0
                    && (matches!(
                        stage.as_str(),
                        "WD" | "CD" | "CDV" | "DTS" | "DTR" | "FDIS" | "TS" | "TR" | "IS"
                    ) || schema == "2017B6"
                        && matches!(
                            stage.as_str(),
                            "draftDC"
                                | "DC"
                                | "draftDC2"
                                | "DC2"
                                | "draftCD"
                                | "draftCD2"
                                | "CD2"
                                | "draftCD3"
                                | "CD3"
                                | "draftCDV"
                                | "draftDTS"
                                | "draftDTR"
                                | "draftFDIS"
                                | "draftTS"
                                | "draftTR"
                                | "draftIS"
                                | "CDPAS"
                                | "DPAS"
                                | "PAS"
                        ))
            });
        if !valid {
            return Err(DriverError::ValidationError(
                "invalid immutable NSD identity provenance".into(),
            ));
        }
        Ok(())
    }
}

/// The durable host assigns source roles; native code cannot promote opaque document bytes.
#[derive(Clone, Debug)]
pub enum Provenance {
    /// Supporting bytes provide neither an engineering model nor activation permission.
    Document,
    /// Original SCL syntax release; it is independent of mapping/ACSI editions.
    Scl { profile: String },
    /// Exact schema-validated namespace coordinates, independent of applicability/edition.
    Nsd {
        /// Original NSD schema coordinates, independent of namespace/component coordinates.
        schema: String,
        /// Actual identity owner with its independent component/application coordinates.
        identity: NsdIdentity,
    },
    /// An isolated association whose identity cannot be used as production evidence.
    DraftMms {
        /// Host-owned draft reference.
        draft_id: Uuid,
        /// Draft at the actual start of the acquisition operation.
        draft_revision: u64,
        /// Canonical literal address and port, independent of the device label.
        endpoint: String,
        /// Installed native driver bytes.
        driver_sha256: [u8; 32],
        /// Host-issued acquisition identity.
        capture_id: Uuid,
        /// Revision of the temporary connection proposal.
        configuration_epoch: u64,
        /// Actual scope of the original association.
        association_epoch: u64,
        /// Host start time.
        started_at: DateTime<Utc>,
        /// End of capture.
        completed_at: DateTime<Utc>,
    },
    /// A real captured association interval and the exact configuration fences it observed.
    Mms {
        /// Durable capture owner channel.
        channel_id: i32,
        /// Positive desired configuration revision at the capture boundary.
        configuration_revision: u64,
        /// Host-generated capture identity, never supplied as a role by HTTP.
        capture_id: Uuid,
        /// Exact positive ingress configuration generation.
        configuration_epoch: u64,
        /// Actual positive MMS association generation.
        association_epoch: u64,
        /// Host capture start, independent of device source time.
        started_at: DateTime<Utc>,
        /// Complete host capture finish.
        completed_at: DateTime<Utc>,
        /// Explicit same-revision documentary evidence, distinct from actual device capabilities.
        declarations: CapturedDeclarationProvenance,
    },
}

/// Exact original bytes retain the host's memory owner through Bytes::from_owner.
pub struct Original {
    /// Verified SHA-256 of the complete durable original.
    pub digest: AssetDigest,
    /// Authoritative committed source role and provenance.
    provenance: OriginalProvenance,
    /// Immutable original, whose clones continue to retain host byte admission.
    pub bytes: Bytes,
}

enum OriginalProvenance {
    Local(Provenance),
    Received(BackingOwner<Provenance, ByteLease>),
}

impl Original {
    /// Retain the source role assigned by the original engineering store.
    pub fn new(digest: AssetDigest, provenance: Provenance, bytes: Bytes) -> Self {
        Self {
            digest,
            provenance: OriginalProvenance::Local(provenance),
            bytes,
        }
    }

    pub(crate) fn received(
        digest: AssetDigest,
        provenance: BackingOwner<Provenance, ByteLease>,
        bytes: Bytes,
    ) -> Self {
        Self {
            digest,
            provenance: OriginalProvenance::Received(provenance),
            bytes,
        }
    }

    /// Borrow the exact committed role while its received metadata remains admitted.
    pub fn provenance(&self) -> &Provenance {
        match &self.provenance {
            OriginalProvenance::Local(value) => value,
            OriginalProvenance::Received(value) => value,
        }
    }
}

/// Compiled immutable graphs retain their actual host admission through their last reader.
pub struct Compiled<T: Send + Sync + 'static> {
    /// Protocol-owned immutable graph; no host-specific model wrapper crosses the ABI.
    model: T,
    /// Actual conservative model reservation, distinct from original-byte admission.
    pub reserved_bytes: usize,
    _owner: CompilationOwner,
}
impl<T: Send + Sync + 'static> Compiled<T> {
    /// Borrow the graph while retaining its inseparable admission owner.
    /// Even an exclusively downcast owned value cannot move the model out.
    ///
    /// ```compile_fail
    /// use ng_gateway_sdk::engineering::Compiled;
    /// let compiled = Compiled::new(vec![1_u8], 1, Box::new(()));
    /// let detached = compiled.model;
    /// ```
    pub fn model(&self) -> &T {
        &self.model
    }

    /// Move a complete graph and its actual reservation into one inseparable owner.
    pub fn new(model: T, reserved_bytes: usize, owner: Box<dyn Send + Sync>) -> Self {
        Self {
            model,
            reserved_bytes,
            _owner: CompilationOwner::Local { _owner: owner },
        }
    }
}

/// The native protocol downcasts only its own canonical graph type from this real ABI port.
pub trait Graph: DowncastSync + Send + Sync {}
impl_downcast!(sync Graph);
impl<T: Send + Sync + 'static> Graph for Compiled<T> {}

/// Protocol-owned compiled value; its host reservation cannot be detached by downcasting.
pub trait Artifact: DowncastSync + Send + Sync {}
impl_downcast!(sync Artifact);
impl<T: Send + Sync + 'static> Artifact for T {}

/// One synchronous source compilation, executed and joined by the host engineering owner.
pub trait Compilation: Send + 'static {
    /// Complete construction envelope, excluding already admitted original model owners.
    fn max_bytes(&self) -> usize;
    /// Cumulative relationship/type work; the host independently caps this allowance.
    fn max_work(&self) -> usize;
    /// No runtime, IO or child tasks may be created by this synchronous operation.
    fn execute(self: Box<Self>, context: CompileContext<'_>) -> DriverResult<CompilationValue>;
}

/// Original authority and independent host limits carried into the actual CPU job.
pub struct CompileContext<'a> {
    /// Never extended when the native observer disappears or the job is queued.
    pub deadline: Instant,
    cancellation: &'a dyn Fn() -> bool,
    /// Complete admitted construction bytes for the protocol-owned value.
    pub max_bytes: usize,
    /// Cumulative admitted source relationship/type work.
    pub max_work: usize,
}

impl<'a> CompileContext<'a> {
    /// Bind one synchronous job to its actual borrowed cancellation and admitted limits.
    pub fn new(
        deadline: Instant,
        max_bytes: usize,
        max_work: usize,
        cancellation: &'a dyn Fn() -> bool,
    ) -> Self {
        Self {
            deadline,
            cancellation,
            max_bytes,
            max_work,
        }
    }

    /// Check the original owner without renewing or transferring its authority.
    pub fn is_cancelled(&self) -> bool {
        (self.cancellation)()
    }

    /// Check the original authority without depending on a native Tokio runtime.
    pub fn check(&self) -> DriverResult<()> {
        if self.is_cancelled() {
            return Err(DriverError::ServiceUnavailable);
        }
        if Instant::now() >= self.deadline {
            return Err(DriverError::Timeout(Duration::ZERO));
        }
        Ok(())
    }
}

/// A complete CPU result and its conservative logical retention charge.
pub struct CompilationValue {
    /// Immutable protocol value, never a caller-supplied serialized model.
    pub value: Box<dyn Artifact>,
    /// Actual retained value bytes, bounded by the job's admitted construction envelope.
    pub retained_bytes: usize,
}

/// The host attaches byte admission before exposing any native compiled result.
pub struct CompilationOutput {
    value: Box<dyn Artifact>,
    /// Result storage and its complete native value stay charged until the last Arc drops.
    pub reserved_bytes: usize,
    _owner: CompilationOwner,
}

enum CompilationOwner {
    Local { _owner: Box<dyn Send + Sync> },
    Native { _owner: Shared<HostObject> },
}

impl CompilationOutput {
    /// Attach actual host admission only after the owned CPU job has completed.
    pub fn new(
        value: Box<dyn Artifact>,
        reserved_bytes: usize,
        owner: Box<dyn Send + Sync>,
    ) -> Self {
        Self {
            value,
            reserved_bytes,
            _owner: CompilationOwner::Local { _owner: owner },
        }
    }

    pub(crate) fn with_native(
        value: Box<dyn Artifact>,
        reserved_bytes: usize,
        owner: Shared<HostObject>,
    ) -> Self {
        Self {
            value,
            reserved_bytes,
            _owner: CompilationOwner::Native { _owner: owner },
        }
    }

    /// Borrow a canonical native value while retaining its inseparable host admission.
    pub fn value<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.value.as_ref().downcast_ref::<T>()
    }

    /// Move this uniquely received value into its canonical typed owner with the original lease.
    pub fn into_compiled<T: Send + Sync + 'static>(
        self: Arc<Self>,
    ) -> DriverResult<Arc<Compiled<T>>> {
        let Self {
            value,
            reserved_bytes,
            _owner,
        } = Arc::try_unwrap(self).map_err(|_| {
            DriverError::ExecutionError("typed compilation result was already shared".into())
        })?;
        let value = value
            .downcast::<T>()
            .map_err(|_| DriverError::ValidationError("foreign typed compilation result".into()))?;
        Ok(Arc::new(Compiled {
            model: *value,
            reserved_bytes,
            _owner,
        }))
    }
}

/// Documentary source evidence retains its own admitted canonical SDK contract.
#[derive(Clone)]
pub enum DeclarationSource {
    /// SCL, NSD and supporting originals do not own an MMS capture-time declaration snapshot.
    NotApplicable,
    /// A real MMS original explicitly recorded no same-revision declaration snapshot.
    Unrecorded,
    /// Exact historical snapshot digest and complete bounded documentary values.
    Published {
        /// Digest of the original full captured publication/snapshot, not a current contract hash.
        snapshot_digest: AssetDigest,
        /// Full canonical declaration contract with inseparable host byte admission.
        contract: Arc<Compiled<IedContract>>,
    },
}

impl DeclarationSource {
    /// Full documentary values and their capture digest must agree with the actual source role.
    pub fn validate(&self, provenance: &Provenance) -> DriverResult<()> {
        match (self, provenance) {
            (
                Self::NotApplicable,
                Provenance::Scl { .. } | Provenance::Nsd { .. } | Provenance::Document,
            ) => Ok(()),
            (
                Self::Unrecorded,
                Provenance::DraftMms { .. }
                | Provenance::Mms {
                    declarations: CapturedDeclarationProvenance::Unrecorded {},
                    ..
                },
            ) => Ok(()),
            (
                Self::Published {
                    snapshot_digest,
                    contract,
                },
                Provenance::Mms {
                    declarations:
                        CapturedDeclarationProvenance::Published {
                            snapshot_digest: expected,
                        },
                    ..
                },
            ) if snapshot_digest == expected && contract.reserved_bytes > 0 => {
                contract
                    .model()
                    .validate()
                    .map_err(|error| DriverError::ValidationError(error.to_string()))?;
                if contract
                    .model()
                    .retained_bytes()
                    .map_err(|error| DriverError::ValidationError(error.to_string()))?
                    > contract.reserved_bytes
                {
                    return Err(DriverError::ValidationError(
                        "native declaration exceeds its retained owner".into(),
                    ));
                }
                Ok(())
            }
            _ => Err(DriverError::ValidationError(
                "full native declaration evidence contradicts original provenance".into(),
            )),
        }
    }
}

/// One bounded read authority, inherited unchanged from the preparation owner.
#[derive(Clone)]
pub struct ReadContext {
    /// Original absolute preparation deadline.
    pub deadline: Instant,
    /// Retirement denies new work; started reads stay owned through actual completion.
    pub cancel: CancellationToken,
    /// Additional caller bound; the host still applies its independent startup policy.
    pub max_bytes: usize,
    /// Caller bound for complete compact graph ownership; the host applies its own budget.
    pub max_model_bytes: usize,
}

/// Only the host store can resolve a content identity into trustworthy original provenance.
#[async_trait]
pub trait Originals: Send + Sync + 'static {
    /// Verify durable metadata, exact bytes and their lifetime admission before returning.
    async fn read(&self, digest: AssetDigest, context: ReadContext) -> DriverResult<Original>;
    /// Verify the original and supply the limits for reconstructing its model locally.
    async fn model_input(
        &self,
        digest: AssetDigest,
        context: ReadContext,
    ) -> DriverResult<ModelInput>;
    /// Reserve host-global count/bytes before CPU work, retain its job through actual join,
    /// and attach result admission before returning across the native boundary.
    async fn compile(
        &self,
        job: Box<dyn Compilation>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>>;
}

/// Offline construction cannot substitute caller-supplied bytes or source roles.
pub struct Unavailable;
#[async_trait]
impl Originals for Unavailable {
    async fn read(&self, _: AssetDigest, _: ReadContext) -> DriverResult<Original> {
        Err(DriverError::ServiceUnavailable)
    }
    async fn model_input(&self, _: AssetDigest, _: ReadContext) -> DriverResult<ModelInput> {
        Err(DriverError::ServiceUnavailable)
    }
    async fn compile(
        &self,
        _: Box<dyn Compilation>,
        _: Instant,
        _: CancellationToken,
    ) -> DriverResult<Arc<CompilationOutput>> {
        Err(DriverError::ServiceUnavailable)
    }
}

#[cfg(test)]
mod declaration_source_tests {
    use super::*;
    use declarations::{
        DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
    };
    use std::error::Error as StdError;

    fn contract() -> IedContract {
        let digest = AssetDigest::from([1; 32]);
        IedContract {
            substitution: vec![],
            manufacturer: None,
            model: None,
            firmware: None,
            domains: vec!["LD".into()],
            documents: vec![DocumentReference {
                digest,
                roles: vec![DocumentRole::Pics],
                label: "Original source".into(),
                locator: None,
            }],
            parts: vec![PartDeclaration {
                part: StandardPart::Mapping81,
                edition: Edition {
                    major: 2,
                    amendment: 0,
                },
                publication: "IEC 61850-8-1:2011".into(),
                sources: vec![digest],
            }],
        }
    }

    #[test]
    fn capture_role_digest_and_complete_retention_must_agree() -> Result<(), Box<dyn StdError>> {
        let digest = AssetDigest::from([2; 32]);
        let now = Utc::now();
        let published = Provenance::Mms {
            channel_id: 1,
            configuration_revision: 3,
            capture_id: Uuid::new_v4(),
            configuration_epoch: 1,
            association_epoch: 1,
            started_at: now,
            completed_at: now,
            declarations: CapturedDeclarationProvenance::Published {
                snapshot_digest: digest,
            },
        };
        let value = contract();
        let bytes = value.retained_bytes()?;
        let declaration = DeclarationSource::Published {
            snapshot_digest: digest,
            contract: Arc::new(Compiled::new(value, bytes, Box::new(()))),
        };
        declaration.validate(&published)?;
        assert!(DeclarationSource::Unrecorded.validate(&published).is_err());
        assert!(DeclarationSource::NotApplicable
            .validate(&published)
            .is_err());
        assert!(declaration
            .validate(&Provenance::Scl {
                profile: "2007B4".into()
            })
            .is_err());
        let wrong = DeclarationSource::Published {
            snapshot_digest: AssetDigest::from([3; 32]),
            contract: Arc::new(Compiled::new(contract(), bytes, Box::new(()))),
        };
        assert!(wrong.validate(&published).is_err());
        let too_small = DeclarationSource::Published {
            snapshot_digest: digest,
            contract: Arc::new(Compiled::new(contract(), 1, Box::new(()))),
        };
        assert!(too_small.validate(&published).is_err());
        let mut unrecorded = published.clone();
        let Provenance::Mms { declarations, .. } = &mut unrecorded else {
            return Err("fixture role".into());
        };
        *declarations = CapturedDeclarationProvenance::Unrecorded {};
        DeclarationSource::Unrecorded.validate(&unrecorded)?;
        assert!(declaration.validate(&unrecorded).is_err());
        DeclarationSource::NotApplicable.validate(&Provenance::Nsd {
            schema: "2017B6".into(),
            identity: NsdIdentity::Applicability {
                version: 1,
                date: "2024-01-01".into(),
            },
        })?;
        Ok(())
    }
}
