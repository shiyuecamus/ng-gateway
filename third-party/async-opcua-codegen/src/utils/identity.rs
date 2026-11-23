//! Admitted immutable identifier backing shared by its actual metadata owners.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::context::GenerationContext,
};
use ng_gateway_runtime::admission::ByteLease;
use std::{
    fmt,
    hash::{Hash, Hasher},
    sync::Arc,
};

/// No weak handles escape this owner; backing precedes the lease in destruction order.
pub(crate) struct IdentityValue<T> {
    /// Exact owned text/byte backing used by every shared identifier observer.
    pub(crate) value: T,
    /// Original allocation domain, for actual text/byte capacity only.
    _lease: ByteLease,
}
impl<T: PartialEq> PartialEq for IdentityValue<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}
impl<T: Eq> Eq for IdentityValue<T> {}
impl<T: Hash> Hash for IdentityValue<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value.hash(state)
    }
}
impl<T> fmt::Debug for IdentityValue<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("admitted identifier backing")
    }
}
fn admission(bytes: usize, context: &GenerationContext) -> Result<ByteLease, CodeGenError> {
    context.check()?;
    context
        .budget
        .reserve(bytes)
        .ok_or_else(|| CodeGenError::new(CodeGenErrorKind::Quota))
}
impl IdentityValue<String> {
    /// Admit actual URI/string backing before copying; private Arc control storage is not charged.
    pub(crate) fn text(
        value: &str,
        context: &GenerationContext,
    ) -> Result<Arc<Self>, CodeGenError> {
        let lease = admission(value.len(), context)?;
        let mut text = String::new();
        text.try_reserve_exact(value.len())
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
        if text.capacity() != value.len() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "unsupported identity text capacity",
            )));
        }
        text.push_str(value);
        context.check()?;
        Ok(Arc::new(Self {
            value: text,
            _lease: lease,
        }))
    }
    /// Decode one URI percent layer directly into an admitted original-domain buffer.
    pub(crate) fn uri(
        encoded: &str,
        context: &GenerationContext,
    ) -> Result<Arc<Self>, CodeGenError> {
        let size = percent_encoding::percent_decode_str(encoded).count();
        let lease = admission(size, context)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
        if bytes.capacity() != size {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "unsupported decoded URI capacity",
            )));
        }
        bytes.extend(percent_encoding::percent_decode_str(encoded));
        let value = String::from_utf8(bytes).map_err(|_| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "namespace URI percent bytes are not UTF8",
            ))
        })?;
        iri_string::types::UriStr::new(&value).map_err(|_| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "decoded namespace is not an absolute URI",
            ))
        })?;
        context.check()?;
        Ok(Arc::new(Self {
            value,
            _lease: lease,
        }))
    }
}
impl IdentityValue<Vec<u8>> {
    /// Retain exact decoded opaque bytes under their original shared owner.
    pub(crate) fn bytes(
        value: &[u8],
        context: &GenerationContext,
    ) -> Result<Arc<Self>, CodeGenError> {
        let lease = admission(value.len(), context)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(value.len())
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
        if bytes.capacity() != value.len() {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "unsupported opaque identity capacity",
            )));
        }
        bytes.extend_from_slice(value);
        context.check()?;
        Ok(Arc::new(Self {
            value: bytes,
            _lease: lease,
        }))
    }
}
