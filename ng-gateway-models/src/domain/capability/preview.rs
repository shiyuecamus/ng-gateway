//! Local public-certificate observation contract shared by host admission and HTTP input.

use crate::{
    authentication::Permission,
    constants::SYSTEM_ADMIN_ROLE_CODE,
    enums::common::{EntityType, Operation},
};

/// Certificate facts have input/output bounds and authority, without an installed native target.
pub struct CertificatePreviewContract;
impl CertificatePreviewContract {
    /// Existing public-file upload boundary, including surrounding PEM whitespace.
    pub const MAX_UPLOAD_BYTES: usize = 128 * 1024;
    /// Existing decoded public-certificate boundary.
    pub const MAX_DER_BYTES: usize = 64 * 1024;
    /// Complete HTTP form admits two parser windows for framing and part headers.
    pub const MAX_MULTIPART_BYTES: usize = Self::MAX_UPLOAD_BYTES + 128 * 1024;
    /// Escaped names, SAN arrays and DER base64 share this final encoded output boundary.
    pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
}

impl From<CertificatePreviewContract> for Permission {
    /// Project the exact endpoint alternatives through the returned permission's canonical conversion.
    fn from(_: CertificatePreviewContract) -> Self {
        Permission::Any(vec![
            Permission::AnyRole(vec![SYSTEM_ADMIN_ROLE_CODE.into()]),
            Permission::Resource {
                resource: EntityType::App.to_string(),
                operation: Operation::Write.to_string(),
            },
            Permission::Resource {
                resource: EntityType::Channel.to_string(),
                operation: Operation::Write.to_string(),
            },
            Permission::Scope("certificate:preview".into()),
        ])
    }
}
