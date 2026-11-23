//! Immutable original-session snapshots with admitted stable nonce storage.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    session::SessionNonce,
    ByteString, StatusCode,
};
use std::{alloc::Layout, pin::Pin};

/// Shared retirement moves the Box handle; published inline nonce bytes stay pinned.
#[derive(Clone)]
pub(crate) struct SessionCredentials {
    pub(super) inner: SharedDecoded<Pin<Box<CredentialData>>>,
}

/// Rotation shares the unchanged original certificate without another DER allocation.
pub(super) struct CredentialData {
    nonce: SessionNonce,
    certificate: Option<SharedDecoded<ByteString>>,
}

impl SessionCredentials {
    /// Validate nonce length before admitting original-session certificate and owner storage.
    pub(crate) fn new(
        nonce: &ByteString,
        certificate: &ByteString,
        budget: &ByteBudget,
    ) -> Result<Self, StatusCode> {
        let nonce = SessionNonce::try_from(nonce)?;
        let certificate = if certificate.is_null_or_empty() {
            None
        } else {
            Some(
                SharedDecoded::build(DecodeScope::new(budget), |scope| {
                    certificate.try_clone(scope)
                })
                .map_err(|error| error.status())?,
            )
        };
        Self::admit(nonce, certificate, budget)
    }

    fn admit(
        nonce: SessionNonce,
        certificate: Option<SharedDecoded<ByteString>>,
        budget: &ByteBudget,
    ) -> Result<Self, StatusCode> {
        let inner = SharedDecoded::build(DecodeScope::new(budget), |scope| {
            scope.reserve_layout(Layout::new::<CredentialData>())?;
            Ok(Box::pin(CredentialData { nonce, certificate }))
        })
        .map_err(|error| error.status())?;
        Ok(Self { inner })
    }

    /// Successful activation rotates its one-use nonce and retains exact original certificate bytes.
    pub(crate) fn rotate(&self, nonce: &ByteString) -> Result<Self, StatusCode> {
        let nonce = SessionNonce::try_from(nonce)?;
        if nonce == self.inner.nonce {
            return Err(StatusCode::BadNonceInvalid);
        }
        Self::admit(
            nonce,
            self.inner.certificate.clone(),
            self.inner.allocation_budget(),
        )
    }

    /// Borrow exact original wire bytes, including any original certificate chain.
    pub(crate) fn certificate(&self) -> &ByteString {
        const ABSENT: ByteString = ByteString { value: None };
        self.inner
            .certificate
            .as_ref()
            .map_or(&ABSENT, AsRef::as_ref)
    }

    /// Borrow a bounded protocol nonce, distinct from the channel key-derivation nonce.
    pub(crate) fn nonce(&self) -> &[u8] {
        self.inner.nonce.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Protocol-invalid nonce lengths are rejected before certificate or shared-owner allocation.
    #[test]
    fn native_session_credentials_invalid_nonce_never_retains_certificate() {
        for length in [0, 31, 129, 4096] {
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                    .expect("test budget admission")
            };
            let nonce = ByteString::from(vec![1; length]);
            let certificate = ByteString::from(vec![2; 16384]);
            assert!(matches!(
                SessionCredentials::new(&nonce, &certificate, &budget),
                Err(StatusCode::BadNonceInvalid)
            ));
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
    }

    /// All original certificate bytes remain charged through rotation and the final observer.
    #[test]
    fn native_session_credentials_rotation_shares_original_certificate_and_credit(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let nonce = ByteString::from([1u8; 32].as_slice());
        let certificate = ByteString::from(vec![0xa5; 16384]);
        let current = SessionCredentials::new(&nonce, &certificate, &budget)?;
        let observer = current.clone();
        let before = budget.used_bytes();
        assert!(before >= certificate.len());
        let rotated = current.rotate(&ByteString::from([2u8; 128].as_slice()))?;
        assert!(std::ptr::eq(
            current.certificate().as_ref().as_ptr(),
            rotated.certificate().as_ref().as_ptr()
        ));
        assert!(
            budget.used_bytes() - before < certificate.len(),
            "Nonce rotation copied the full retained certificate"
        );
        drop(current);
        drop(rotated);
        assert_eq!(observer.nonce(), [1u8; 32]);
        assert!(budget.used_bytes() >= 16384 + ByteBudget::control_bytes().expect("root layout"));
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Failed fresh-version admission preserves the current nonce and allows recovery after release.
    #[test]
    fn native_session_credentials_full_domain_rotation_refuses_and_recovers(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(8192).expect("test quota total"))
                .expect("test budget admission")
        };
        let original = ByteString::from([1u8; 32].as_slice());
        let current = SessionCredentials::new(&original, &ByteString::null(), &budget)?;
        let baseline = budget.used_bytes();
        let full = budget
            .reserve(budget.limit() - baseline)
            .ok_or(StatusCode::BadInternalError)?;
        let fresh = ByteString::from([2u8; 32].as_slice());
        assert!(matches!(
            current.rotate(&fresh),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
        assert_eq!(current.nonce(), original.as_ref());
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(full);
        assert_eq!(budget.used_bytes(), baseline);
        assert!(matches!(
            current.rotate(&original),
            Err(StatusCode::BadNonceInvalid)
        ));
        let next = current.rotate(&fresh)?;
        assert_eq!(next.nonce(), fresh.as_ref());
        drop(current);
        drop(next);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

#[cfg(test)]
impl Drop for CredentialData {
    fn drop(&mut self) {
        stable_nonce_tests::observe(self.nonce.as_ref().as_ptr() as usize);
    }
}
#[cfg(test)]
mod stable_nonce_tests {
    use super::*;
    use std::cell::Cell;
    thread_local! {
        static RETIRED_NONCE: Cell<usize> = const { Cell::new(0) };
    }
    pub(super) fn observe(address: usize) {
        let _ = RETIRED_NONCE.try_with(|value| value.set(address));
    }
    #[test]
    fn native_published_nonce_stays_at_original_address_through_final_shared_retirement(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let credentials = SessionCredentials::new(
            &ByteString::from([1u8; 32].as_slice()),
            &ByteString::from(vec![7; 4096]),
            &budget,
        )?;
        let published = credentials.nonce().as_ptr() as usize;
        let observer = credentials.clone();
        drop(credentials);
        assert_eq!(observer.nonce().as_ptr() as usize, published);
        RETIRED_NONCE.with(|value| value.set(0));
        drop(observer);
        assert_eq!(
            RETIRED_NONCE.with(Cell::get),
            published,
            "published inline nonce moved during shared-block retirement"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
