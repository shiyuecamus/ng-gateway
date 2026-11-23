//! Native cloning preserves typed facts while admitting every new heap allocation first.

use super::DecodeScope;
use crate::{
    diagnostic_info::DiagnosticBits,
    extension_object::{body::ExtensionBody, ExtensionObject},
    guid::Guid,
    node_id::NodeId,
    session::{SessionAuthenticationToken, SessionNonce},
    DataEncoding, DateTime, DateTimeUtc, EncodingResult, Error, StatusCode,
};

/// Clone a value into the caller's existing allocation scope.
/// The caller must retain that scope in the actual result owner; this never creates a new budget.
/// Existing immutable admitted body observers share their original owner instead of copying it.
pub trait AdmittedClone: Sized {
    /// Admit backing and container metadata before any copy or payload factory.
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self>;
}

macro_rules! copy_value {
    ($($value:ty),* $(,)?) => {$(
        impl AdmittedClone for $value {
            fn try_clone(&self, _scope: &DecodeScope) -> EncodingResult<Self> {
                Ok(*self)
            }
        }
    )*};
}

copy_value!(
    (),
    bool,
    i8,
    u8,
    i16,
    u16,
    i32,
    u32,
    i64,
    u64,
    i128,
    u128,
    f32,
    f64,
    Guid,
    StatusCode,
    DateTimeUtc,
    DiagnosticBits,
);

impl AdmittedClone for DateTime {
    fn try_clone(&self, _scope: &DecodeScope) -> EncodingResult<Self> {
        // The wrapper contains one fixed-size UTC value; no wire conversion loses precision.
        Ok(*self)
    }
}

impl AdmittedClone for SessionNonce {
    fn try_clone(&self, _scope: &DecodeScope) -> EncodingResult<Self> {
        Ok(self.clone())
    }
}

impl AdmittedClone for SessionAuthenticationToken {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        let original = scope.allocation_lease()?;
        if !self.is_admitted_by(original.budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Session credential belongs to another contextual copy domain",
            ));
        }
        Ok(self.clone())
    }
}

impl AdmittedClone for NodeId {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        NodeId::try_clone(self, scope)
    }
}

impl AdmittedClone for DataEncoding {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        if let Self::Other(name) = self {
            let original = scope.allocation_lease()?;
            if !name.is_admitted_by(original.budget()) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Data encoding name belongs to another contextual copy domain",
                ));
            }
        }
        Ok(self.clone())
    }
}

impl AdmittedClone for String {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        scope.reserve_array::<u8>(self.len())?;
        let mut value = String::new();
        value.try_reserve_exact(self.len()).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot clone admitted native text",
            )
        })?;
        if value.capacity() != self.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Native text clone backing differs from admission",
            ));
        }
        value.push_str(self);
        Ok(value)
    }
}

impl<T: AdmittedClone> AdmittedClone for Option<T> {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        self.as_ref()
            .map(|value| value.try_clone(scope))
            .transpose()
    }
}

impl<T: AdmittedClone> AdmittedClone for Vec<T> {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        scope.reserve_array::<T>(self.len())?;
        let mut values = Vec::new();
        values.try_reserve_exact(self.len()).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot clone admitted native array",
            )
        })?;
        if std::mem::size_of::<T>() != 0 && values.capacity() != self.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Native array clone backing differs from admission",
            ));
        }
        for value in self {
            values.push(value.try_clone(scope)?);
        }
        Ok(values)
    }
}

impl<T: AdmittedClone> AdmittedClone for Box<T> {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        scope.reserve_array::<T>(1)?;
        Ok(Box::new(self.as_ref().try_clone(scope)?))
    }
}

impl<T: Copy, const N: usize> AdmittedClone for [T; N] {
    fn try_clone(&self, _scope: &DecodeScope) -> EncodingResult<Self> {
        Ok(*self)
    }
}

impl AdmittedClone for ExtensionObject {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        self.validate_scope(scope)?;
        Ok(self.clone())
    }
}

impl<T> AdmittedClone for ExtensionBody<T> {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        let original = scope.allocation_lease()?;
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.allocation_budget(),
            original.budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Typed dynamic body belongs to another contextual copy domain",
            ));
        }
        Ok(self.clone())
    }
}
