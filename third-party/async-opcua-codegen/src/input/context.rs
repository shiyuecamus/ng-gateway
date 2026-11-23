//! Original generation authority and declared input-work limits.
use crate::error::{CodeGenError, CodeGenErrorKind};
use ng_gateway_runtime::{admission::ByteBudget, cancellation::Cancellation};
use std::time::Instant;

/// Caller-owned authority; cloning preserves its original deadline and cancellation.
#[derive(Clone)]
pub struct GenerationContext {
    /// Original aggregate domain, shared with the caller rather than recreated.
    pub(crate) budget: ByteBudget,
    /// Original runtime cancellation family, with its retained original owner.
    cancellation: Cancellation,
    /// Fixed monotonic operation deadline, copied unchanged into owned results.
    deadline: Instant,
}
impl GenerationContext {
    /// Capture the original caller's resources without deriving a fresh deadline.
    pub fn new(
        budget: ByteBudget,
        cancellation: Cancellation,
        deadline: Instant,
    ) -> Result<Self, CodeGenError> {
        let context = Self {
            budget,
            cancellation,
            deadline,
        };
        context.check()?;
        Ok(context)
    }
    /// Check admission immediately before work and before result publication.
    pub(crate) fn check(&self) -> Result<(), CodeGenError> {
        if self.cancellation.is_cancelled() {
            return Err(CodeGenError::new(CodeGenErrorKind::Cancelled));
        }
        if Instant::now() >= self.deadline {
            return Err(CodeGenError::new(CodeGenErrorKind::Deadline));
        }
        Ok(())
    }
}

/// Logical source and parser-work bounds; opaque allocations still require their own audit.
#[derive(Clone, Copy, Debug)]
pub struct InputLimits {
    /// Maximum declared source files, excluding the configuration itself.
    pub sources: usize,
    /// Maximum bytes in one source file.
    pub file_bytes: usize,
    /// Maximum raw bytes across configuration and all sources.
    pub total_bytes: usize,
    /// Maximum XML element nesting before the recursive native tree loader.
    pub xml_depth: usize,
    /// Maximum nodes accepted by the native XML tree parser.
    pub xml_nodes: u32,
    /// Maximum raw '<' and '=' counts controlling native initial reservations.
    pub xml_markers: usize,
    /// Maximum attributes in one XML start or empty element.
    pub xml_attributes: usize,
    /// Maximum bytes in one XML qualified element name.
    pub xml_name_bytes: usize,
    /// Maximum namespace URI entries before any u16 index conversion.
    pub namespaces: usize,
    /// Maximum exact URI bytes before percent decoding or shared-owner allocation.
    pub namespace_uri_bytes: usize,
    /// Maximum raw bytes in one complete CSV record, excluding its terminator.
    pub csv_record_bytes: usize,
    /// Maximum CSV records.
    pub csv_rows: usize,
}
impl Default for InputLimits {
    fn default() -> Self {
        Self {
            sources: 64,
            file_bytes: 64 * 1024 * 1024,
            total_bytes: 256 * 1024 * 1024,
            xml_depth: 128,
            xml_nodes: 2_000_000,
            xml_markers: 2_000_000,
            xml_attributes: 128,
            xml_name_bytes: 1024,
            namespaces: 65535,
            namespace_uri_bytes: 4096,
            csv_record_bytes: 4096,
            csv_rows: 131072,
        }
    }
}
impl InputLimits {
    /// Reject ineffective bounds instead of treating zero as unlimited.
    pub(crate) fn validate(self) -> Result<(), CodeGenError> {
        if self.sources == 0
            || self.sources > 4096
            || self.file_bytes == 0
            || self.file_bytes > self.total_bytes
            || self.xml_depth == 0
            || self.xml_depth > 256
            || self.xml_nodes == 0
            || self.xml_markers == 0
            || self.xml_attributes == 0
            || self.xml_name_bytes == 0
            || self.namespace_uri_bytes == 0
            || self.namespaces == 0
            || self.namespaces > 65535
            || self.csv_record_bytes == 0
            || self.csv_rows == 0
        {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "invalid generation input limits",
            )));
        }
        Ok(())
    }
}
