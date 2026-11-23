//! Opaque retained browse continuation values keep the original decoded byte owner.

use super::browse::InnerResultItem;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, Decoded},
    ByteString, Error, StatusCode,
};
use std::{
    fmt,
    hash::{Hash, Hasher},
};

/// One retained token shares its actual backing between followup and cleanup owners.
pub(super) struct Continuation {
    /// Private sharing prevents raw extraction or weak metadata owners bypassing admission.
    inner: SharedDecoded<ByteString>,
}

impl Continuation {
    /// Transfer a response field into its own admitted owner without copying token bytes.
    pub(super) fn take(
        batch: Decoded<Vec<InnerResultItem>>,
        index: usize,
    ) -> Result<(Self, Decoded<Vec<InnerResultItem>>), Error> {
        let backing = batch
            .get(index)
            .and_then(|item| item.cp.as_ref())
            .and_then(|value| value.value.as_ref())
            .map(Vec::capacity)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "missing retained continuation field",
                )
            })?;
        let (part, remaining) = batch
            .partition(backing, |mut items| {
                let value = items.get_mut(index).and_then(|item| item.cp.take());
                (value, items)
            })
            .map_err(|status| {
                Error::new(status, "continuation transfer exceeds original admission")
            })?;
        let part = part
            .try_map(|value| value.ok_or(StatusCode::BadInternalError))
            .map_err(|status| Error::new(status, "continuation field changed during transfer"))?;
        Ok((
            Self {
                inner: SharedDecoded::from(part),
            },
            remaining,
        ))
    }

    /// Borrow protocol bytes while the opaque runtime owner remains alive.
    pub(super) fn value(&self) -> &ByteString {
        self.inner.as_ref()
    }

    /// Reject foreign domains before retaining the token in another browser operation.
    pub(super) fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.inner.is_admitted_by(budget)
    }
}
impl Clone for Continuation {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}
impl fmt::Debug for Continuation {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("Continuation")
            .field("bytes", &self.value().as_ref().len())
            .finish_non_exhaustive()
    }
}
impl PartialEq for Continuation {
    fn eq(&self, other: &Self) -> bool {
        self.value() == other.value()
    }
}
impl Eq for Continuation {}
impl Hash for Continuation {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        self.value().hash(hasher);
    }
}
