//! Host engineering operations and the retained response boundary.

use crate::{
    authentication::AuthenticatedPrincipal,
    domain::{
        engineering::{
            AssetInfo, AssetPreview, BrowsePage, BrowseRequest, CaptureRequest, ComparisonPage,
            ComparisonRequest, EngineeringOriginal, EngineeringStatus, MappingPreview,
            MappingRequest,
        },
        engineering_goose::{SourcePlan, SourceRequest},
    },
    error::{engineering::EngineeringError, NGError, NGResult},
    web::input::RequestInput,
};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_runtime::admission::output::{Buffer as OutputBuffer, Output};
use ng_gateway_sdk::engineering::{AssetDigest, NsdRole};
use serde::{Serialize, Serializer};
use std::{
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult, Write},
    time::Instant,
};

/// Host admission moves from the page through serialization to the last body clone.
/// This port exposes no executor, semaphore or storage implementation to callers.
pub trait EngineeringBodyReservation: Send + Sync {
    /// Conservative body bound owned by this exact response.
    fn capacity(&self) -> usize;
    /// Validate the encoded length and retain its actual bytes through transport ownership.
    fn into_body(self: Box<Self>, bytes: OutputBuffer) -> NGResult<Bytes>;
}

/// A bounded page keeps its response admission even after the service worker finishes.
pub struct EngineeringOutput<T> {
    /// The selected declaration metadata, without transport envelopes.
    pub page: T,
    /// Host-owned admission cannot be separated from consuming this output.
    reservation: Box<dyn EngineeringBodyReservation>,
}

impl<T: Serialize> Serialize for EngineeringOutput<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The owning admission remains live while the complete payload is counted or encoded.
        self.page.serialize(serializer)
    }
}

impl<T> EngineeringOutput<T> {
    /// The host attaches real admission before returning a page to its caller.
    pub fn new(page: T, reservation: Box<dyn EngineeringBodyReservation>) -> Self {
        Self { page, reservation }
    }

    /// Transform an admitted response without detaching its byte ownership.
    pub fn map<U>(self, transform: impl FnOnce(T) -> U) -> EngineeringOutput<U> {
        EngineeringOutput {
            page: transform(self.page),
            reservation: self.reservation,
        }
    }

    /// Count the complete transport envelope before allocating original-domain output backing.
    pub fn encode_json<S: Serialize>(&self, value: &S) -> NGResult<OutputBuffer> {
        let mut counter = EncodedLength {
            used: 0,
            remaining: self.reservation.capacity(),
        };
        serde_json::to_writer(&mut counter, value)
            .map_err(|_| EngineeringError::Capacity("encoded engineering response bytes"))?;
        let owner = Output::current()
            .map_err(|error| EngineeringError::io("original engineering output owner", error))?;
        let mut bytes = OutputBuffer::new(owner)
            .map_err(|_| EngineeringError::Capacity("encoded engineering response allocation"))?;
        serde_json::to_writer(&mut bytes, value).map_err(|error| match error.io_error_kind() {
            Some(StdErrorKind::OutOfMemory | StdErrorKind::WouldBlock) => NGError::from(
                EngineeringError::Capacity("encoded engineering response allocation"),
            ),
            Some(StdErrorKind::TimedOut) => NGError::from(EngineeringError::Deadline),
            _ => NGError::from(error),
        })?;
        Ok(bytes)
    }

    /// Drop the intermediate DTO and transfer admission into the encoded response owner.
    pub fn into_body(self, bytes: OutputBuffer) -> NGResult<Bytes> {
        let Self { page, reservation } = self;
        drop(page);
        reservation.into_body(bytes)
    }
}

struct EncodedLength {
    used: usize,
    remaining: usize,
}
impl Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or_else(|| IoError::other("engineering body byte admission exceeded"))?;
        self.used += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> StdResult<()> {
        Ok(())
    }
}

/// Host-owned offline engineering interface; no dynamic-driver connection dependency.
#[async_trait]
pub trait Engineering: Send + Sync + 'static {
    /// Report actual ingestion availability and its admission limits.
    fn status(&self) -> EngineeringStatus;
    /// Observe one transport upload rejected by the installed per-file byte limit.
    fn record_original_file_limit_refusal(&self);
    /// Capture actual registered observations and persist their complete immutable source.
    async fn capture_mms(
        &self,
        request: RequestInput<CaptureRequest>,
        principal: AuthenticatedPrincipal,
        deadline: Instant,
    ) -> RequestInput<NGResult<AssetInfo>>;
    /// Validate complete source bytes, persist them, then return committed metadata.
    async fn import_scl(
        &self,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo>;
    /// Validate original NSD with its pinned schema, then persist exact namespace facts.
    async fn import_nsd(
        &self,
        role: NsdRole,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo>;
    /// Persist opaque supporting bytes; this operation never interprets or activates a model.
    async fn import_document(
        &self,
        bytes: Vec<u8>,
        principal: AuthenticatedPrincipal,
    ) -> NGResult<AssetInfo>;
    /// Read committed source metadata without compiling document bytes.
    async fn asset_info(&self, digest: AssetDigest) -> NGResult<AssetInfo>;
    /// Read one immutable asset's bounded server-selection page.
    async fn preview(
        &self,
        digest: AssetDigest,
        offset: usize,
        limit: usize,
    ) -> NGResult<EngineeringOutput<AssetPreview>>;
    /// Browse one digest-bound page without any live driver or IO during traversal.
    async fn browse(
        &self,
        digest: AssetDigest,
        request: RequestInput<BrowseRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<BrowsePage>>>;
    /// Compare explicit declaration/observation roles without driver IO or activation.
    async fn compare(
        &self,
        request: RequestInput<ComparisonRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<ComparisonPage>>>;
    /// Preflight one exact GOOSE source from immutable SCL and captured MMS evidence.
    async fn plan_goose_source(
        &self,
        request: RequestInput<SourceRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<SourcePlan>>>;
    /// Compile an entire digest-bound proposal, without publication or driver IO.
    async fn compile_mapping(
        &self,
        digest: AssetDigest,
        request: RequestInput<MappingRequest>,
    ) -> RequestInput<NGResult<EngineeringOutput<MappingPreview>>>;
    /// Retrieve original bytes after a digest and durable-reference integrity check.
    async fn original(&self, digest: AssetDigest) -> NGResult<EngineeringOriginal>;
}
