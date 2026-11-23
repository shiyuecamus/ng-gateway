//! Original-domain multipart and single-certificate PEM ownership.

use actix_multipart::Multipart;
use actix_web::http::header::HeaderMap;
use actix_web::{
    error::PayloadError,
    http::{header, header::DispositionParam},
    web,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use ng_gateway_error::{web::WebError, NGError, WebResult};
use ng_gateway_models::domain::capability::{
    preview::CertificatePreviewContract, ObservationPublication,
};
use ng_gateway_pki::pem::{Document, Limits, Role};
use ng_gateway_runtime::admission::ByteLease;
use std::{future::ready, mem::size_of, sync::Arc};
use zeroize::Zeroize;

/// Backing retires before its original credit and invocation authority.
pub(super) struct Upload {
    bytes: Vec<u8>,
    _credit: ByteLease,
    publication: Arc<dyn ObservationPublication>,
}
impl AsRef<[u8]> for Upload {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
impl Drop for Upload {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}
impl Upload {
    /// Reserve the actual backing before vector allocation or decoder construction.
    fn new(capacity: usize, publication: &Arc<dyn ObservationPublication>) -> WebResult<Self> {
        publication.check().map_err(WebError::from)?;
        let credit = publication
            .context()
            .allocation_budget()
            .reserve(capacity)
            .ok_or_else(exhausted)?;
        let mut upload = Self {
            bytes: Vec::new(),
            _credit: credit,
            publication: Arc::clone(publication),
        };
        upload
            .bytes
            .try_reserve_exact(capacity)
            .map_err(|_| exhausted())?;
        if upload.bytes.capacity() != capacity {
            return Err(exhausted());
        }
        Ok(upload)
    }

    /// Never let vector growth allocate outside the already admitted capacity.
    fn append(&mut self, bytes: &[u8]) -> WebResult<()> {
        self.publication.check().map_err(WebError::from)?;
        if self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_none_or(|size| size > self.bytes.capacity())
        {
            return Err(WebError::BadRequest(
                "Certificate upload is too large".into(),
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// Consume the bounded wire upload before the maintained multipart parser can retain it.
    pub(super) async fn read(
        headers: &HeaderMap,
        mut payload: web::Payload,
        publication: &Arc<dyn ObservationPublication>,
    ) -> WebResult<Self> {
        let consume = async {
            let mut raw = Self::new(CertificatePreviewContract::MAX_MULTIPART_BYTES, publication)?;
            while let Some(chunk) = payload.next().await {
                raw.append(
                    &chunk
                        .map_err(actix_multipart::MultipartError::from)
                        .map_err(WebError::from)?,
                )?;
            }
            Self::file(headers, raw, publication).await
        };
        let revoked = Arc::clone(publication).revoked().map_err(WebError::from)?;
        tokio::select! { biased;
            _ = revoked => {
                publication.check().map_err(WebError::from)?;
                Err(WebError::from(NGError::ServiceUnavailable))
            },
            result = consume => {
                if result.is_ok() { publication.check().map_err(WebError::from)?; }
                result
            },
        }
    }

    /// Reserve source-bound parser scratch before MIME, headers or part values are constructed.
    async fn file(
        headers: &HeaderMap,
        raw: Self,
        publication: &Arc<dyn ObservationPublication>,
    ) -> WebResult<Self> {
        let content_type_bytes = headers
            .get(header::CONTENT_TYPE)
            .map_or(0, |value| value.len());
        if content_type_bytes > 64 * 1024 {
            return Err(WebError::BadRequest(
                "Certificate form header is too large".into(),
            ));
        }
        // Locked actix-multipart0.8.5 keeps a64KiB parser window. Its part
        // HeaderMap (at most32 entries), ContentDisposition parameter Vec,
        // decoded strings and MIME parameter storage are admitted together.
        // A regular parameter needs at least four encoded bytes (a=b;), with
        // one final parameter allowed without its separator. Vec growth may
        // retain old capacity plus twice that capacity. The remaining32x and
        // fixed charge cover strings/MIME metadata, buffers, maps and state.
        let header_input = raw
            .bytes
            .len()
            .min(64 * 1024)
            .checked_add(content_type_bytes)
            .ok_or_else(exhausted)?;
        let parameters = header_input / 4 + 1;
        let parameter_storage = parameters
            .checked_mul(size_of::<DispositionParam>())
            .and_then(|bytes| bytes.checked_mul(3))
            .ok_or_else(exhausted)?;
        let scratch = header_input
            .checked_mul(32)
            .and_then(|bytes| bytes.checked_add(parameter_storage))
            .and_then(|bytes| bytes.checked_add(256 * 1024))
            .ok_or_else(exhausted)?;
        let _scratch_credit = publication
            .context()
            .allocation_budget()
            .reserve(scratch)
            .ok_or_else(exhausted)?;
        let bytes = Bytes::from_owner(raw);
        let source = stream::once(ready(Ok::<Bytes, PayloadError>(bytes)));
        let mut multipart = Multipart::new(headers, source);
        let mut field = multipart
            .next()
            .await
            .ok_or_else(|| WebError::BadRequest("Certificate file is required".into()))??;
        let mut file = Self::new(CertificatePreviewContract::MAX_UPLOAD_BYTES, publication)?;
        while let Some(chunk) = field.next().await {
            file.append(&chunk?)?;
        }
        drop(field);
        if multipart.next().await.is_some() {
            return Err(WebError::BadRequest(
                "Exactly one certificate file is required".into(),
            ));
        }
        Ok(file)
    }

    /// DER stays borrowed; PEM decodes once into an exact pre-admitted caller buffer.
    pub(super) fn der(&self) -> WebResult<Der<'_>> {
        self.publication.check().map_err(WebError::from)?;
        let start = self
            .bytes
            .iter()
            .position(|byte| !byte.is_ascii_whitespace())
            .unwrap_or(self.bytes.len());
        if !self.bytes[start..].starts_with(b"-----BEGIN ") {
            if self.bytes.is_empty() || self.bytes.len() > CertificatePreviewContract::MAX_DER_BYTES
            {
                return Err(invalid());
            }
            return Ok(Der::Borrowed(&self.bytes));
        }
        let document = Document::parse(
            &self.bytes,
            Role::Certificates,
            Limits {
                encoded_bytes: CertificatePreviewContract::MAX_UPLOAD_BYTES,
                decoded_block_bytes: CertificatePreviewContract::MAX_DER_BYTES,
                decoded_total_bytes: CertificatePreviewContract::MAX_DER_BYTES,
                blocks: 1,
            },
        )
        .map_err(|_| invalid())?;
        let block = document
            .blocks()
            .next()
            .ok_or_else(invalid)?
            .map_err(|_| invalid())?;
        let mut decoded = Self::new(block.decoded_len(), &self.publication)?;
        decoded.bytes.resize(block.decoded_len(), 0);
        block
            .decode_into(&mut decoded.bytes)
            .map_err(|_| invalid())?;
        self.publication.check().map_err(WebError::from)?;
        Ok(Der::Decoded(decoded))
    }

    /// Test fixtures use the real pre-allocation path without bypassing its byte owner.
    #[cfg(test)]
    pub(super) fn fixture(
        bytes: &[u8],
        publication: &Arc<dyn ObservationPublication>,
    ) -> WebResult<Self> {
        let mut upload = Self::new(bytes.len(), publication)?;
        upload.append(bytes)?;
        Ok(upload)
    }
}

/// Immutable DER facts retain their actual decoded owner when PEM required a new allocation.
pub(super) enum Der<'a> {
    /// Binary DER borrows the admitted uploaded backing unchanged.
    Borrowed(&'a [u8]),
    /// PEM retains its exact admitted decoded destination.
    Decoded(Upload),
}
impl AsRef<[u8]> for Der<'_> {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Decoded(upload) => upload.as_ref(),
        }
    }
}

/// Fixed diagnostics do not echo private input or attacker-controlled MIME/PEM text.
fn invalid() -> WebError {
    WebError::BadRequest("Upload exactly one valid public certificate".into())
}
/// Exhaustion stays in the original host domain and never creates a replacement pool.
fn exhausted() -> WebError {
    WebError::TooManyRequests
}
