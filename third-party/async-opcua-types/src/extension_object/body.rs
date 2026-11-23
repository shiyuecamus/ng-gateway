//! Checked typed observers retain the original concrete Box and its admission.

use super::{DynEncodable, ExtensionObject};
use crate::{
    admission::{shared::SharedDecoded, Decoded},
    EncodingResult, Error, StatusCode,
};
use ng_gateway_runtime::admission::ByteBudget;
use std::{any::Any, fmt, marker::PhantomData, ops::Deref};

/// A typed immutable observer of an admitted dynamic body.
/// Cloning never copies `T` or its backing and does not require `T: Clone`.
///
/// ```
/// use opcua_types::{admission::Decoded, ContextOwned, Error, Range, StatusCode};
/// use opcua_types::extension_object::{body::ExtensionBody, ExtensionObject};
/// let context = ContextOwned::new_default(
///     opcua_types::namespaces::NamespaceMap::try_default()?,
///     opcua_types::DecodingOptions::default(),
/// );
/// let object = ExtensionObject::build(context.context().allocation_scope()?, |_| {
///     Ok(Range { low: 1.0, high: 2.0 })
/// })?;
/// let view = ExtensionBody::<Range>::try_from(object)
///     .map_err(|_| Error::new(StatusCode::BadTypeMismatch, "fixture type mismatch"))?;
/// let original_box: Decoded<Box<Range>> = Decoded::try_from(view)?;
/// assert_eq!(original_box.high, 2.0);
/// # Ok::<(), Error>(())
/// ```
pub struct ExtensionBody<T> {
    /// Only pointer ownership moves after publication; the concrete body stays in its Box.
    owner: SharedDecoded<Box<dyn DynEncodable>>,
    /// The private construction boundary proves this observer's concrete type.
    concrete: PhantomData<T>,
}

impl<T> Clone for ExtensionBody<T> {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner.clone(),
            concrete: PhantomData,
        }
    }
}

impl<T> fmt::Debug for ExtensionBody<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExtensionBody")
            .field("type_name", &std::any::type_name::<T>())
            .finish_non_exhaustive()
    }
}

impl<T: Any + Send + Sync> AsRef<T> for ExtensionBody<T> {
    fn as_ref(&self) -> &T {
        let value: &(dyn Any + Send + Sync) = self.owner.as_ref().as_ref();
        match value.downcast_ref() {
            Some(value) => value,
            // Every construction boundary checks or creates this exact concrete type.
            None => unreachable!("A typed extension body cannot change its private concrete type"),
        }
    }
}

impl<T: Any + Send + Sync> Deref for ExtensionBody<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.as_ref()
    }
}

impl<T: Any + Send + Sync + PartialEq> PartialEq for ExtensionBody<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl<T: Any + Send + Sync + Eq> Eq for ExtensionBody<T> {}

impl<T> ExtensionBody<T> {
    /// Borrow the original aggregate domain retained through the last observer.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.owner.allocation_budget()
    }
}

impl<T: Any + Send + Sync> TryFrom<ExtensionObject> for ExtensionBody<T> {
    type Error = ExtensionObject;

    fn try_from(mut object: ExtensionObject) -> Result<Self, Self::Error> {
        if !object.inner_is::<T>() {
            return Err(object);
        }
        match object.body.take() {
            Some(owner) => Ok(Self {
                owner,
                concrete: PhantomData,
            }),
            None => Err(object),
        }
    }
}

impl<T> From<ExtensionBody<T>> for ExtensionObject {
    fn from(body: ExtensionBody<T>) -> Self {
        Self {
            body: Some(body.owner),
        }
    }
}

impl<T: DynEncodable> From<Decoded<Box<T>>> for ExtensionBody<T> {
    fn from(body: Decoded<Box<T>>) -> Self {
        // The existing admitted Box and its original data credit remain intact.
        let owner = SharedDecoded::map(body, |body| body as Box<dyn DynEncodable>);
        Self {
            owner,
            concrete: PhantomData,
        }
    }
}

impl<T: Any + Send + Sync> TryFrom<ExtensionBody<T>> for Decoded<Box<T>> {
    type Error = Error;

    fn try_from(body: ExtensionBody<T>) -> EncodingResult<Self> {
        let decoded: Decoded<Box<dyn DynEncodable>> = Decoded::try_from(body.owner)?;
        decoded
            .try_map(|body| {
                let body: Box<dyn Any + Send + Sync> = body;
                body.downcast::<T>()
                    .map_err(|_| StatusCode::BadInternalError)
            })
            .map_err(|status| Error::new(status, "Typed extension body lost its concrete type"))
    }
}
