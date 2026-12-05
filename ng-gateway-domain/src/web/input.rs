//! Explicit HTTP data ownership across accepted application work.

use fallible_collections::FallibleBox;
use ng_gateway_runtime::{
    admission::{output::Output, ByteBudget, ByteLease, DataLease},
    allocation::{PreparedShared, Shared},
};
use serde::{Serialize, Serializer};
use std::{
    alloc::Layout,
    fmt::Debug,
    future::Future,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    ops::Deref,
    time::Instant,
};

/// Original application input and checked process domain, independent of a waiter.
/// HTTP origins preserve pre-authentication arrival; genuine startup origins retain the
/// actual activation entry, original startup deadline/cancellation, and existing host owner.
pub trait RequestOrigin: Debug + Send + Sync + 'static {
    /// Return the original process domain, never an equivalent numeric quota.
    fn allocation_budget(&self) -> &ByteBudget;
    /// Preserve HTTP reception before authentication/extraction, or actual startup activation entry.
    fn received_at(&self) -> Instant;
    /// Preserve an explicit business deadline, independently of transport reading.
    /// Services still derive their configured deadlines from the original reception.
    fn deadline(&self) -> Option<Instant>;
    /// Fence new work and publication without extending the original lifetime.
    fn check(&self) -> StdResult<()>;
    /// Create native response ownership using the deadline bound by extraction.
    fn output_owner(&self) -> StdResult<Output>;
}

/// Typed data and its actual backing receipt travel together through consumers.
///
/// The typed value retires first. A repository or persistent consumer can retain
/// the shared byte receipt independently after it has accepted actual storage.
/// No HTTP origin or receipt can be reconstructed from deserialized wire fields.
pub struct RequestInput<T> {
    value: T,
    credit: Shared<DataLease>,
    origin: Shared<dyn RequestOrigin>,
}

impl<T> RequestInput<T> {
    /// Admit the receipt's physical shared storage before invoking the decoder.
    pub fn new<F>(origin: Shared<dyn RequestOrigin>, make: F) -> StdResult<Self>
    where
        F: FnOnce() -> StdResult<(T, ByteLease)>,
    {
        origin.check()?;
        let budget = origin.allocation_budget().clone();
        let storage = PreparedShared::<DataLease>::try_new(&budget)?;
        let (value, credit) = make()?;
        if !credit.is_admitted_by(&budget) {
            drop(value);
            drop(credit);
            return Err(StdErrorKind::InvalidInput.into());
        }
        if let Err(error) = origin.check() {
            drop(value);
            drop(credit);
            return Err(error);
        }
        // This publishes already allocated storage; initialization performs no
        // allocation after the decoder has produced its independently owned data.
        let credit = match storage.initialize(DataLease::from(credit)) {
            Ok(credit) => credit,
            Err(error) => {
                drop(value);
                return Err(error);
            }
        };
        Ok(Self {
            value,
            credit,
            origin,
        })
    }

    /// Keep the original origin available to the actual receiving owner.
    pub fn origin(&self) -> &Shared<dyn RequestOrigin> {
        &self.origin
    }

    /// A native or persistent consumer retains this exact admitted storage receipt.
    pub fn storage_credit(&self) -> &Shared<DataLease> {
        &self.credit
    }

    /// Preserve a response/error capability while the actual value moves to its owner.
    pub fn context(&self) -> RequestInput<()> {
        RequestInput {
            value: (),
            credit: self.credit.clone(),
            origin: self.origin.clone(),
        }
    }

    /// Reserve receiving-owner backing before a Box, batch or conversion is constructed.
    pub fn reserve(&self, bytes: usize) -> StdResult<()> {
        self.check()?;
        self.credit.grow(bytes)
    }

    /// Copy or derive real receiving storage while retaining its charge in this data owner.
    pub fn derive<U>(
        &self,
        make: impl FnOnce() -> StdResult<(U, ByteLease)>,
    ) -> StdResult<RequestInput<U>> {
        self.check()?;
        let (value, mut credit) = make()?;
        if let Err(error) = self.credit.merge(&mut credit).and_then(|()| self.check()) {
            drop(value);
            return Err(error);
        }
        Ok(self.context().map(|()| value))
    }

    /// Transfer data and its explicitly retained capability at a real adapter boundary.
    pub fn into_parts(self) -> InputParts<T> {
        let Self {
            value,
            credit,
            origin,
        } = self;
        InputParts {
            value,
            retention: InputRetention { credit, origin },
        }
    }

    /// Admit a receiving owner's concrete Box before invoking its physical allocator.
    pub fn boxed(self) -> RequestInput<StdResult<Box<T>>> {
        if let Err(error) = self.reserve(Layout::new::<T>().size()) {
            return self.map(|_| Err(error));
        }
        self.map(|value| {
            <Box<T> as FallibleBox<T>>::try_new(value).map_err(|_| StdErrorKind::OutOfMemory.into())
        })
    }

    /// Build the existing batch API's one-element backing before moving its DTO.
    pub fn singleton(self) -> RequestInput<StdResult<Vec<T>>> {
        if let Err(error) = self.reserve(Layout::new::<T>().size()) {
            return self.map(|_| Err(error));
        }
        let mut values = Vec::new();
        if values.try_reserve_exact(1).is_err()
            || (mem::size_of::<T>() != 0 && values.capacity() != 1)
        {
            return self.map(|_| Err(StdErrorKind::OutOfMemory.into()));
        }
        self.map(|value| {
            values.push(value);
            Ok(values)
        })
    }

    /// Recheck the captured business authority and explicit deadline before effects.
    pub fn check(&self) -> StdResult<()> {
        self.origin.check()
    }

    /// Move data into another representation without returning its original credit.
    /// Any additional backing required by `map` must be admitted before this call.
    pub fn map<U>(self, map: impl FnOnce(T) -> U) -> RequestInput<U> {
        let Self {
            value,
            credit,
            origin,
        } = self;
        RequestInput {
            value: map(value),
            credit,
            origin,
        }
    }

    /// Retain data admission until the actual accepted future retires its captures.
    /// Call this inside the existing business owner when work survives HTTP cancellation.
    pub async fn then<U, F, Work>(self, make: F) -> RequestInput<U>
    where
        F: FnOnce(T) -> Work,
        Work: Future<Output = U>,
    {
        let Self {
            value,
            credit,
            origin,
        } = self;
        // The work future is created after both retained owners and is destroyed
        // before those owners on completion, error, or cancellation of this waiter.
        let value = make(value).await;
        RequestInput {
            value,
            credit,
            origin,
        }
    }
}

/// Named parts retain data-before-receipt destruction when an adapter is abandoned.
pub struct InputParts<T> {
    /// Actual typed data is the first field retired by default destruction.
    pub value: T,
    /// The receiving owner keeps this until it has transferred or retired actual data.
    pub retention: InputRetention,
}

/// A final output or storage adapter retains the original shared receipt and origin.
#[derive(Clone)]
pub struct InputRetention {
    credit: Shared<DataLease>,
    origin: Shared<dyn RequestOrigin>,
}

impl InputRetention {
    /// Keep the same checked original arrival in the final producing adapter.
    pub fn origin(&self) -> &Shared<dyn RequestOrigin> {
        &self.origin
    }
    /// A persistent/native consumer retains this exact shared storage receipt.
    pub fn storage_credit(&self) -> &Shared<DataLease> {
        &self.credit
    }
    /// Reassemble an already admitted transformation without returning any credit.
    pub fn wrap<T>(self, value: T) -> RequestInput<T> {
        RequestInput {
            value,
            credit: self.credit,
            origin: self.origin,
        }
    }
}

impl<T: Copy> RequestInput<T> {
    /// Return a copy only after the actual operation has retired its owned input.
    pub fn into_copy(self) -> T {
        self.value
    }
}

impl<T, E> RequestInput<Result<T, E>> {
    /// Both success and error retain admission until their actual consumer retires.
    pub fn transpose(self) -> Result<RequestInput<T>, RequestInput<E>> {
        let Self {
            value,
            credit,
            origin,
        } = self;
        match value {
            Ok(value) => Ok(RequestInput {
                value,
                credit,
                origin,
            }),
            Err(value) => Err(RequestInput {
                value,
                credit,
                origin,
            }),
        }
    }
}

impl<T> Deref for RequestInput<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Serialize> Serialize for RequestInput<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}
