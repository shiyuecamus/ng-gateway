//! Aggregate decoded allocation admission shared by one synchronous message decode.

/// Canonical immutable shared values and their original-domain allocation owners.
pub mod shared;

/// Contextful cloning admits real new backing before copying a native value.
pub mod cloning;

/// Construction vectors account for capacity and replacement peaks before element factories.
pub mod buffer;

use crate::encoding::{EncodingResult, Error};
use crate::StatusCode;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    alloc::Layout,
    fmt,
    future::Future,
    ops::Deref,
    sync::{Arc, Mutex},
};

/// Retain the aggregate charge while a native message is being constructed.
/// Context clones borrow this same scope rather than creating separate limits.
pub struct DecodeScope {
    /// The lock only protects synchronous accounting and is never held over decode or IO.
    lease: Mutex<ByteLease>,
}

impl fmt::Debug for DecodeScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DecodeScope")
            .finish_non_exhaustive()
    }
}

/// A native decoded value retains admission through its final consumer.
pub struct Decoded<T> {
    /// Payload fields retire before the original allocation credit.
    value: T,
    /// Last field: typed extraction cannot detach the retained charge.
    lease: ByteLease,
}

impl<T: fmt::Display> fmt::Display for Decoded<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, formatter)
    }
}
impl<T: std::error::Error + 'static> std::error::Error for Decoded<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.value)
    }
}

impl<T: fmt::Debug> fmt::Debug for Decoded<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Decoded")
            .field("value", &self.value)
            .field("retained_bytes", &self.lease.bytes())
            .finish()
    }
}

impl<T> Deref for Decoded<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> AsRef<T> for Decoded<T> {
    fn as_ref(&self) -> &T {
        &self.value
    }
}

impl<T> Decoded<T> {
    /// Clone an independent borrowed input only after each actual backing reservation.
    /// The supplied original scope becomes the real returned value owner.
    pub fn cloned(source: &T, scope: DecodeScope) -> EncodingResult<Self>
    where
        T: cloning::AdmittedClone,
    {
        let value = source.try_clone(&scope)?;
        Ok(scope.finish(value))
    }

    /// Check the original aggregate domain when ownership crosses a runtime boundary.
    pub(crate) fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.lease.is_admitted_by(budget)
    }

    /// Borrow the original domain retained by this actual value owner.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.lease.budget()
    }

    /// Exact payload credit transferable with `partition`, excluding live domain control.
    pub const fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }

    /// Move a known admitted part into a separate owner without releasing aggregate credit.
    /// The caller accounts for the transferred backing; both results retain the original domain.
    pub fn partition<U, V>(
        self,
        bytes: usize,
        project: impl FnOnce(T) -> (U, V),
    ) -> Result<(Decoded<U>, Decoded<V>), StatusCode> {
        if bytes > self.lease.bytes() {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        let Self { value, mut lease } = self;
        let Some(part) = lease.split(bytes) else {
            // The intact payload must retire before its original credit on an invariant failure.
            drop(value);
            return Err(StatusCode::BadInternalError);
        };
        let (left, right) = project(value);
        Ok((
            Decoded {
                value: left,
                lease: part,
            },
            Decoded {
                value: right,
                lease,
            },
        ))
    }

    /// Type-check a body while retaining its charge through successful extraction.
    /// Copy errors cannot carry an owned payload beyond its allocation guard.
    pub fn try_map<U, E: Copy>(
        self,
        project: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<Decoded<U>, E> {
        let Self { value, lease } = self;
        match project(value) {
            Ok(value) => Ok(Decoded { value, lease }),
            Err(error) => Err(error),
        }
    }

    /// Complete synchronous input work with an independently admitted result in the same domain.
    /// The factory must construct new output backing or retain an intrinsic guarded subowner;
    /// it must not detach naked input allocations into a zero-charge result.
    pub fn map_owned<U>(
        self,
        project: impl FnOnce(T, ByteBudget) -> EncodingResult<Decoded<U>>,
    ) -> EncodingResult<Decoded<U>> {
        let Self { value, lease } = self;
        let output = project(value, lease.budget().clone())?;
        if !output.is_admitted_by(lease.budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Completed work returned another allocation domain",
            ));
        }
        // Actual input work has retired; an independently constructed output keeps its own credit.
        drop(lease);
        Ok(output)
    }

    /// Keep original input credit through asynchronous work, then publish its independent result.
    /// Cancellation destroys the actual future/input before the original lease is released.
    pub async fn map_async<U, F: Future<Output = EncodingResult<Decoded<U>>>>(
        self,
        project: impl FnOnce(T, ByteBudget) -> F,
    ) -> EncodingResult<Decoded<U>> {
        let Self { value, lease } = self;
        let output = project(value, lease.budget().clone()).await?;
        if !output.is_admitted_by(lease.budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Completed async work returned another allocation domain",
            ));
        }
        drop(lease);
        Ok(output)
    }

    /// Admit storage created by a typed projection before allocating it.
    pub fn reserve_array<U>(&mut self, count: usize) -> Result<(), StatusCode> {
        let layout =
            Layout::array::<U>(count).map_err(|_| StatusCode::BadEncodingLimitsExceeded)?;
        if !self.lease.grow(layout.size()) {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        Ok(())
    }

    /// Combine responses from one aggregate domain into their common final owner.
    pub fn merge<U, V>(
        mut self,
        mut other: Decoded<U>,
        project: impl FnOnce(T, U) -> V,
    ) -> Result<Decoded<V>, StatusCode> {
        if !self.lease.merge(&mut other.lease) {
            return Err(StatusCode::BadInternalError);
        }
        let Self { value: left, lease } = self;
        let Decoded {
            value: right,
            lease: empty,
        } = other;
        drop(empty);
        Ok(Decoded {
            value: project(left, right),
            lease,
        })
    }

    /// Append admitted fields to an existing owner after transferring their original credit.
    pub fn append<U>(
        &mut self,
        mut other: Decoded<U>,
        project: impl FnOnce(&mut T, U),
    ) -> Result<(), StatusCode> {
        if !self.lease.is_admitted_by(other.lease.budget()) {
            return Err(StatusCode::BadInvalidArgument);
        }
        // Transfer first: even a caught projection panic cannot retire newly retained credit.
        if !self.lease.merge(&mut other.lease) {
            return Err(StatusCode::BadEncodingLimitsExceeded);
        }
        let Decoded {
            value,
            lease: empty,
        } = other;
        drop(empty);
        project(&mut self.value, value);
        Ok(())
    }

    /// Move a body into its typed view while retaining its original byte owner.
    pub fn map<U>(self, project: impl FnOnce(T) -> U) -> Decoded<U> {
        let Self { value, lease } = self;
        let value = project(value);
        Decoded { value, lease }
    }
}

impl DecodeScope {
    /// Bind a message to its original aggregate domain without allocating payload storage.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            lease: Mutex::new(ByteLease::new(budget.clone())),
        }
    }

    /// Create a zero-charge allocation owner in this exact original message domain.
    /// Poisoning rejects admission rather than inventing a replacement domain.
    pub(crate) fn allocation_lease(&self) -> EncodingResult<ByteLease> {
        let original = self.lease.lock().map_err(|_| {
            Error::new(
                StatusCode::BadInternalError,
                "decoded allocation owner is poisoned",
            )
        })?;
        Ok(ByteLease::new(original.budget().clone()))
    }

    /// Copy immutable text after admitting its UTF-8 payload in this exact factory scope.
    /// The returned handle must remain inside the value finished by this scope. Private Arc
    /// counters, padding and allocator metadata are outside this payload measure.
    pub fn arc_str(&self, text: &str) -> EncodingResult<Arc<str>> {
        self.reserve_layout(Layout::for_value(text))?;
        Ok(Arc::from(text))
    }

    /// Allocate exact vector backing before any element factory in this retained scope.
    /// The enclosing decoder/factory must publish the resulting payload with this same scope.
    pub fn vector<T>(&self, capacity: usize) -> EncodingResult<Vec<T>> {
        let layout = Layout::array::<T>(capacity).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Scoped vector layout overflow",
            )
        })?;
        let mut lease = self.allocation_lease()?;
        if !lease.grow(layout.size()) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Scoped vector exceeds original admission",
            ));
        }
        let mut values = Vec::new();
        values.try_reserve_exact(capacity).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted scoped vector",
            )
        })?;
        if std::mem::size_of::<T>() != 0 && values.capacity() != capacity {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Scoped vector backing differs from admission",
            ));
        }
        self.adopt(Decoded::try_from((values, lease))?)
    }

    /// Fork one actual value owner in the same original domain without creating a new pool.
    pub fn child(&self) -> EncodingResult<Self> {
        Ok(Self {
            lease: Mutex::new(self.allocation_lease()?),
        })
    }

    /// Render into exactly admitted UTF-8 backing; changing displays cannot grow the destination.
    pub fn format(&self, arguments: fmt::Arguments<'_>) -> EncodingResult<String> {
        struct Count(usize);
        impl fmt::Write for Count {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                self.0 = self.0.checked_add(text.len()).ok_or(fmt::Error)?;
                Ok(())
            }
        }
        struct Destination<'a> {
            bytes: &'a mut [u8],
            used: usize,
        }
        impl fmt::Write for Destination<'_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                let end = self.used.checked_add(text.len()).ok_or(fmt::Error)?;
                self.bytes
                    .get_mut(self.used..end)
                    .ok_or(fmt::Error)?
                    .copy_from_slice(text.as_bytes());
                self.used = end;
                Ok(())
            }
        }
        let invalid = || {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Formatted text differs from its admitted length",
            )
        };
        let mut count = Count(0);
        fmt::write(&mut count, arguments).map_err(|_| invalid())?;
        let mut bytes = self.vector::<u8>(count.0)?;
        bytes.resize(count.0, 0);
        let mut destination = Destination {
            bytes: &mut bytes,
            used: 0,
        };
        fmt::write(&mut destination, arguments).map_err(|_| invalid())?;
        if destination.used != count.0 {
            return Err(invalid());
        }
        String::from_utf8(bytes).map_err(|_| invalid())
    }

    /// Adopt a completed temporary allocation before extracting its payload.
    /// The enclosing decoder must finish its complete message as Decoded<T>.
    pub fn adopt<T>(&self, mut admitted: Decoded<T>) -> EncodingResult<T> {
        let mut original = self.lease.lock().map_err(|_| {
            Error::new(
                StatusCode::BadInternalError,
                "decoded allocation owner is poisoned",
            )
        })?;
        if !original.is_admitted_by(admitted.lease.budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "temporary allocation belongs to a different message domain",
            ));
        }
        if !original.merge(&mut admitted.lease) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "temporary allocation credit cannot enter the message owner",
            ));
        }
        let Decoded {
            value,
            lease: empty,
        } = admitted;
        drop(empty);
        Ok(value)
    }

    /// Admit a complete native array allocation before its element decoder runs.
    pub fn reserve_array<T>(&self, count: usize) -> EncodingResult<()> {
        let layout = Layout::array::<T>(count).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "decoded array layout overflow",
            )
        })?;
        self.reserve_layout(layout)
    }

    /// Admit a disjoint owned allocation before allocating or retaining it.
    pub fn reserve_layout(&self, layout: Layout) -> EncodingResult<()> {
        let mut lease = self.lease.lock().map_err(|_| {
            Error::new(
                StatusCode::BadInternalError,
                "decoded allocation owner is poisoned",
            )
        })?;
        if !lease.grow(layout.size()) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "decoded allocation exceeds its aggregate byte admission",
            ));
        }
        Ok(())
    }

    /// Transfer an already admitted subvalue to its own final consumer.
    pub(crate) fn finish_part<T>(&self, value: T, bytes: usize) -> EncodingResult<Decoded<T>> {
        let lease = self
            .lease
            .lock()
            .map_err(|_| {
                Error::new(
                    StatusCode::BadInternalError,
                    "decoded allocation owner is poisoned",
                )
            })?
            .split(bytes)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "decoded subvalue exceeds its original admission",
                )
            })?;
        Ok(Decoded { value, lease })
    }

    /// Transfer the complete charge to a native result without allocating.
    pub fn finish<T>(self, value: T) -> Decoded<T> {
        // Poison recovery only transfers already held credit. reserve_layout
        // rejects any further decoding on a poisoned scope.
        let lease = match self.lease.into_inner() {
            Ok(lease) => lease,
            Err(poisoned) => poisoned.into_inner(),
        };
        Decoded { value, lease }
    }
}

/// Publish an array only when its original lease covers its entire retained capacity.
impl<T> TryFrom<(Vec<T>, ByteLease)> for Decoded<Vec<T>> {
    type Error = Error;
    fn try_from((value, lease): (Vec<T>, ByteLease)) -> EncodingResult<Self> {
        // Construct the drop-ordered owner before any fallible validation.
        let admitted = Self { value, lease };
        let layout = Layout::array::<T>(admitted.value.capacity()).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "admitted array capacity layout overflows",
            )
        })?;
        if layout.size() > admitted.lease.bytes() {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "array capacity exceeds its original allocation credit",
            ));
        }
        Ok(admitted)
    }
}

#[cfg(test)]
mod append_tests {
    use super::*;
    use crate::ByteString;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    /// Append transfers before observation and refuses a foreign guard without changing either owner.
    #[test]
    fn native_decoded_append_preserves_credit_and_rejects_foreign_domain() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(32).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(32).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = DecodeScope::new(&budget).finish(None::<ByteString>);
        let scope = DecodeScope::new(&budget);
        scope.reserve_array::<u8>(8)?;
        let input = scope.finish(vec![7; 8]);
        owner
            .append(input, |owner, bytes| *owner = Some(ByteString::from(bytes)))
            .map_err(|status| Error::new(status, "append failed"))?;
        assert_eq!(
            budget.used_bytes(),
            8 + ByteBudget::control_bytes().expect("root layout")
        );
        let scope = DecodeScope::new(&foreign);
        scope.reserve_array::<u8>(4)?;
        let input = scope.finish(vec![9; 4]);
        assert!(matches!(
            owner.append(input, |owner, bytes| *owner = Some(ByteString::from(bytes))),
            Err(StatusCode::BadInvalidArgument)
        ));
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert!(matches!(owner.as_ref().as_ref(), Some(value) if value.as_ref()==[7; 8]));
        assert_eq!(
            budget.used_bytes(),
            8 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A caught callback panic cannot release the backing which the target has already retained.
    #[test]
    fn native_decoded_append_commits_credit_before_a_projection_can_panic() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(32).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut owner = DecodeScope::new(&budget).finish(None::<ByteString>);
        let scope = DecodeScope::new(&budget);
        scope.reserve_array::<u8>(8)?;
        let input = scope.finish(vec![7; 8]);
        let caught = catch_unwind(AssertUnwindSafe(|| {
            owner.append(input, |owner, bytes| {
                *owner = Some(ByteString::from(bytes));
                panic!("test panic after native field retention");
            })
        }));
        assert!(caught.is_err());
        assert!(matches!(owner.as_ref().as_ref(), Some(value) if value.as_ref()==[7; 8]));
        assert_eq!(
            budget.used_bytes(),
            8 + ByteBudget::control_bytes().expect("root layout")
        );
        drop(owner);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

#[cfg(test)]
mod array_adoption_contracts {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    struct DropWitness {
        budget: ByteBudget,
        seen: Arc<AtomicBool>,
    }
    impl Drop for DropWitness {
        fn drop(&mut self) {
            assert!(
                self.budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"),
                "foreign payload outlived its original charge"
            );
            self.seen.store(true, Ordering::Release);
        }
    }
    #[test]
    fn decoded_array_transfer_checks_domain_and_payload_drop_order() -> EncodingResult<()> {
        let target = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&target);
        scope.reserve_array::<u8>(4)?;
        let prior = vec![1_u8; 4];
        let origin = DecodeScope::new(&foreign);
        let mut lease = origin.allocation_lease()?;
        assert!(lease.grow(std::mem::size_of::<DropWitness>()));
        let seen = Arc::new(AtomicBool::new(false));
        let input = vec![DropWitness {
            budget: foreign.clone(),
            seen: Arc::clone(&seen),
        }];
        let input = Decoded::try_from((input, lease))?;
        assert!(
            matches!(scope.adopt(input),Err(error)if error.status()==StatusCode::BadInvalidArgument)
        );
        assert!(seen.load(Ordering::Acquire));
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(
            target.used_bytes(),
            4 + ByteBudget::control_bytes().expect("root layout")
        );
        let owned = scope.finish(prior);
        assert_eq!(owned.as_slice(), [1, 1, 1, 1]);
        drop(owned);
        assert_eq!(
            target.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    #[test]
    fn decoded_array_rejects_an_undercharged_retained_capacity() -> EncodingResult<()> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let mut lease = scope.allocation_lease()?;
        assert!(lease.grow(4));
        let input = Vec::<u32>::with_capacity(2);
        assert!(input.capacity() >= 2);
        assert!(
            matches!(Decoded::try_from((input,lease)),Err(error)if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
