//! One sequence of operation identities for an exact installed native component.

use ng_gateway_domain::error::{NGError, NGResult};
use ng_gateway_sdk::ffi::abi::NgOperationKey;
use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

/// Typed access to an installed native component or a fixture-provided implementation.
#[derive(Clone, Debug)]
pub(crate) enum ComponentBackend<N, F> {
    Native(N),
    Fixture(F),
}

impl<N, F> ComponentBackend<N, F> {
    pub(crate) fn as_ref(&self) -> ComponentBackend<&N, &F> {
        match self {
            Self::Native(driver) => ComponentBackend::Native(driver),
            Self::Fixture(driver) => ComponentBackend::Fixture(driver),
        }
    }
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) struct OperationScope {
    generation: NonZeroU64,
    next: AtomicU64,
}

impl OperationScope {
    pub(crate) fn new() -> NGResult<Self> {
        let generation = NEXT_GENERATION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |generation| {
                generation.checked_add(1)
            })
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or(NGError::ServiceUnavailable)?;
        Ok(Self {
            generation,
            next: AtomicU64::new(1),
        })
    }

    pub(crate) fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    pub(crate) fn key(&self) -> NGResult<NgOperationKey> {
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| NGError::ServiceUnavailable)?;
        Ok(NgOperationKey {
            id,
            generation: self.generation.get(),
        })
    }
}
