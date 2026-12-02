//! A retained, fixed-width handle to the host's original byte admission owner.

use super::abi::{
    NgBudgetUsage, NgHostBudget, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_RESOURCE_LIMIT,
    NG_STATUS_RESOURCE_RETIRED,
};
use core::{ffi::c_void, num::NonZeroU64};

type ContextCallback = unsafe extern "C" fn(*mut c_void) -> u32;
type ChargeCallback = unsafe extern "C" fn(*mut c_void, u64) -> u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BudgetError {
    #[error("native host budget reached its original limit")]
    Capacity,
    #[error("native host budget has closed admission")]
    Retired,
    #[error("invalid native host budget handle or accounting operation")]
    Invalid,
    #[error("native host budget rejected the operation with status {0}")]
    Callback(u32),
}

impl BudgetError {
    fn status(code: u32) -> Result<(), Self> {
        match code {
            NG_STATUS_OK => Ok(()),
            NG_STATUS_RESOURCE_LIMIT => Err(Self::Capacity),
            NG_STATUS_RESOURCE_RETIRED => Err(Self::Retired),
            NG_STATUS_INVALID_BUFFER => Err(Self::Invalid),
            code => Err(Self::Callback(code)),
        }
    }
}

/// One explicitly retained use of the original host context.
pub struct HostBudget {
    context: *mut c_void,
    generation: NonZeroU64,
    retain_context: ContextCallback,
    release_context: ContextCallback,
    reserve: ChargeCallback,
    relinquish: ChargeCallback,
    usage: unsafe extern "C" fn(*mut c_void) -> NgBudgetUsage,
}

impl HostBudget {
    /// Acquire an owned reference before retaining an ABI budget beyond one call.
    ///
    /// # Safety
    /// The host must supply its canonical live context, and retain that allocation
    /// until the callback has released the last reference. Callbacks must be thread safe.
    pub unsafe fn from_abi(raw: NgHostBudget) -> Result<Self, BudgetError> {
        let (
            Some(retain_context),
            Some(release_context),
            Some(reserve),
            Some(relinquish),
            Some(usage),
        ) = (
            raw.retain_context,
            raw.release_context,
            raw.reserve,
            raw.relinquish,
            raw.usage,
        )
        else {
            return Err(BudgetError::Invalid);
        };
        if raw.context.is_null() {
            return Err(BudgetError::Invalid);
        }
        let generation = NonZeroU64::new(raw.generation).ok_or(BudgetError::Invalid)?;
        // SAFETY: The caller supplies a live context with the specified ABI.
        BudgetError::status(unsafe { retain_context(raw.context) })?;
        Ok(Self {
            context: raw.context,
            generation,
            retain_context,
            release_context,
            reserve,
            relinquish,
            usage,
        })
    }

    /// Obtain another retained reference to this same native owner.
    pub fn try_clone(&self) -> Result<Self, BudgetError> {
        // SAFETY: This value retains the original context, with thread-safe callbacks.
        BudgetError::status(unsafe { (self.retain_context)(self.context) })?;
        Ok(Self {
            context: self.context,
            generation: self.generation,
            retain_context: self.retain_context,
            release_context: self.release_context,
            reserve: self.reserve,
            relinquish: self.relinquish,
            usage: self.usage,
        })
    }

    /// Stable host-issued identity across releases of this native context.
    pub(crate) const fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// Reserve before allocating plugin-owned backing.
    pub fn reserve(&self, bytes: u64) -> Result<HostByteLease, BudgetError> {
        let owner = self.try_clone()?;
        owner.charge(bytes)?;
        Ok(HostByteLease { owner, bytes })
    }

    pub(crate) fn charge(&self, bytes: u64) -> Result<(), BudgetError> {
        // SAFETY: The budget keeps the exact host context live for this call.
        BudgetError::status(unsafe { (self.reserve)(self.context, bytes) })
    }

    pub(crate) fn return_credit(&self, bytes: u64) -> Result<(), BudgetError> {
        // SAFETY: The lease returns only its own original charge.
        BudgetError::status(unsafe { (self.relinquish)(self.context, bytes) })
    }
    pub(crate) fn usage(&self) -> NgBudgetUsage {
        // SAFETY: The retained host context supports original accounting observation.
        unsafe { (self.usage)(self.context) }
    }

    pub(crate) fn same_domain(&self, other: &Self) -> bool {
        self.context == other.context && self.generation == other.generation
    }
}

// SAFETY: The constructor accepts only retained contexts that support calls from every plugin worker.
unsafe impl Send for HostBudget {}
// SAFETY: Host admission operations are thread safe and remain valid until the last explicit release.
unsafe impl Sync for HostBudget {}

impl Drop for HostBudget {
    fn drop(&mut self) {
        // SAFETY: This value has exactly one retained host reference.
        let status = unsafe { (self.release_context)(self.context) };
        if let Err(error) = BudgetError::status(status) {
            tracing::error!(%error, "native host budget context release was refused");
        }
    }
}

/// Exact charge for one owned native allocation or retained projection.
pub struct HostByteLease {
    owner: HostBudget,
    bytes: u64,
}

impl HostByteLease {
    /// Currently reserved bytes, in the original host domain.
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Add charge before retaining additional backing.
    pub fn grow(&mut self, additional: u64) -> Result<(), BudgetError> {
        if additional == 0 {
            return Ok(());
        }
        let bytes = self
            .bytes
            .checked_add(additional)
            .ok_or(BudgetError::Capacity)?;
        self.owner.charge(additional)?;
        self.bytes = bytes;
        Ok(())
    }

    /// Move a disjoint original charge into a separately retained lease.
    pub fn split(&mut self, bytes: u64) -> Result<Self, BudgetError> {
        let remaining = self.bytes.checked_sub(bytes).ok_or(BudgetError::Invalid)?;
        let owner = self.owner.try_clone()?;
        self.bytes = remaining;
        Ok(Self { owner, bytes })
    }

    /// Transfer a charge from another lease of this same host context.
    pub fn merge(&mut self, other: &mut Self) -> Result<(), BudgetError> {
        if !self.owner.same_domain(&other.owner) {
            return Err(BudgetError::Invalid);
        }
        self.bytes = self
            .bytes
            .checked_add(other.bytes)
            .ok_or(BudgetError::Capacity)?;
        other.bytes = 0;
        Ok(())
    }

    /// Return only the credit whose backing has already retired.
    pub fn shrink_to(&mut self, retained: u64) -> Result<(), BudgetError> {
        let released = self
            .bytes
            .checked_sub(retained)
            .ok_or(BudgetError::Invalid)?;
        if released != 0 {
            self.owner.return_credit(released)?;
        }
        self.bytes = retained;
        Ok(())
    }
}

impl Drop for HostByteLease {
    fn drop(&mut self) {
        if self.bytes != 0 {
            if let Err(error) = self.owner.return_credit(self.bytes) {
                tracing::error!(%error, bytes = self.bytes, "native host refused original byte credit");
            }
        }
    }
}
