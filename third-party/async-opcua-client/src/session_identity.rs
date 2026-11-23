//! Immutable, admitted identity of one native server session.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    session::SessionAuthenticationToken,
    NodeId, StatusCode,
};
use parking_lot::RwLock;
use std::{
    fmt,
    sync::{Mutex, MutexGuard},
    time::Instant,
};

pub(crate) mod credentials;
use credentials::SessionCredentials;

/// An immutable admitted server identity retained by its actual observers.
/// The guarded owner retires its shared block before its payload and credit.
#[derive(Clone)]
pub struct SessionIdentity {
    inner: SharedDecoded<IdentityData>,
}

struct IdentityData {
    session_id: NodeId,
    authentication_token: SessionAuthenticationToken,
    credentials: RwLock<Option<SessionCredentials>>,
    activation: tokio::sync::Mutex<()>,
}

impl fmt::Debug for SessionIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionIdentity")
            .finish_non_exhaustive()
    }
}

impl SessionIdentity {
    /// Initialize once before publication; activation uses a separately fenced rotation.
    pub(crate) fn initialize_credentials(
        &self,
        credentials: SessionCredentials,
    ) -> Result<(), StatusCode> {
        if !credentials
            .inner
            .is_admitted_by(self.inner.allocation_budget())
        {
            return Err(StatusCode::BadInvalidArgument);
        }
        let mut current = self.inner.credentials.write();
        if current.is_some() {
            return Err(StatusCode::BadInvalidState);
        }
        *current = Some(credentials);
        Ok(())
    }

    /// Retain the exact immutable version across asynchronous identity-provider work.
    pub(crate) fn credentials(&self) -> Result<SessionCredentials, StatusCode> {
        self.inner
            .credentials
            .read()
            .clone()
            .ok_or(StatusCode::BadSessionIdInvalid)
    }

    /// Serialize one-use nonces under the original request's total deadline.
    pub(crate) async fn begin_activation(
        &self,
        deadline: Instant,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>, StatusCode> {
        if Instant::now() >= deadline {
            return Err(StatusCode::BadTimeout);
        }
        tokio::time::timeout_at(deadline.into(), self.inner.activation.lock())
            .await
            .map_err(|_| StatusCode::BadTimeout)
    }

    /// The caller also holds the active native session fence before committing a version.
    pub(crate) fn replace_credentials(
        &self,
        expected: &SessionCredentials,
        next: SessionCredentials,
    ) -> Result<(), StatusCode> {
        if !next.inner.is_admitted_by(self.inner.allocation_budget()) {
            return Err(StatusCode::BadInvalidArgument);
        }
        let mut current = self.inner.credentials.write();
        if !current
            .as_ref()
            .is_some_and(|value| SharedDecoded::ptr_eq(&value.inner, &expected.inner))
        {
            return Err(StatusCode::BadInvalidState);
        }
        let retired = current.replace(next);
        drop(current);
        drop(retired);
        Ok(())
    }

    /// Borrow the diagnostic server session ID without duplicating its backing.
    pub fn session_id(&self) -> &NodeId {
        &self.inner.session_id
    }

    pub(crate) fn authentication_token(&self) -> &SessionAuthenticationToken {
        &self.inner.authentication_token
    }

    /// Admit the actual shared owner and identifiers before publication.
    pub(crate) fn new(
        session_id: &NodeId,
        authentication_token: &SessionAuthenticationToken,
        budget: &ByteBudget,
    ) -> Result<Self, StatusCode> {
        if session_id.is_null() || authentication_token.as_ref().is_null() {
            return Err(StatusCode::BadSessionIdInvalid);
        }
        if !authentication_token.is_admitted_by(budget) {
            return Err(StatusCode::BadInvalidArgument);
        }
        let inner = SharedDecoded::build(DecodeScope::new(budget), |scope| {
            Ok(IdentityData {
                session_id: session_id.try_clone(scope)?,
                authentication_token: authentication_token.clone(),
                credentials: RwLock::new(None),
                activation: tokio::sync::Mutex::new(()),
            })
        })
        .map_err(|error| error.status())?;
        Ok(Self { inner })
    }
}

/// A publication fence is never held over I/O, an await, or application dispatch.
pub(crate) struct SessionAuthority<'a> {
    _publication: MutexGuard<'a, IdentityPublication>,
}

#[derive(Default)]
struct IdentityPublication {
    generation: u64,
    current: Option<SessionIdentity>,
}

/// One cold publication owner keeps identity pairs coherent and fences late cleanup.
#[derive(Default)]
pub(crate) struct SessionIdentitySlot {
    publication: Mutex<IdentityPublication>,
}

impl SessionIdentitySlot {
    /// Poisoning permanently retires authority; payloads always drop after unlocking.
    fn publication(&self) -> Result<MutexGuard<'_, IdentityPublication>, StatusCode> {
        match self.publication.lock() {
            Ok(publication) => Ok(publication),
            Err(error) => {
                let mut publication = error.into_inner();
                publication.generation = u64::MAX;
                let retired = publication.current.take();
                drop(publication);
                drop(retired);
                Err(StatusCode::BadInternalError)
            }
        }
    }

    pub(crate) fn begin_creation(&self) -> Result<u64, StatusCode> {
        let mut publication = self.publication()?;
        publication.generation = publication.generation.saturating_add(1);
        if publication.generation == u64::MAX {
            let retired = publication.current.take();
            drop(publication);
            drop(retired);
            return Err(StatusCode::BadSessionIdInvalid);
        }
        Ok(publication.generation)
    }

    /// Reset and a delayed response cannot publish across each other's generation.
    pub(crate) fn publish(
        &self,
        expected_generation: u64,
        identity: SessionIdentity,
        prepare: impl FnOnce() -> Result<(), StatusCode>,
    ) -> Result<(), StatusCode> {
        let mut publication = self.publication()?;
        if publication.generation != expected_generation || publication.generation == u64::MAX {
            return Err(StatusCode::BadSessionIdInvalid);
        }
        prepare()?;
        let retired = publication.current.replace(identity);
        drop(publication);
        drop(retired);
        Ok(())
    }

    /// Serialize a cold cache publication with identity replacement and retirement.
    pub(crate) fn with_current<R>(
        &self,
        expected: &SessionIdentity,
        action: impl FnOnce() -> Result<R, StatusCode>,
    ) -> Result<R, StatusCode> {
        let publication = self.publication()?;
        if publication.generation == u64::MAX
            || !publication
                .current
                .as_ref()
                .is_some_and(|value| SharedDecoded::ptr_eq(&value.inner, &expected.inner))
        {
            return Err(StatusCode::BadSessionIdInvalid);
        }
        action()
    }

    /// Acquire the exact live identity's generation and unchanged original deadline.
    pub(crate) fn acquire<'a>(
        &'a self,
        expected: &SessionIdentity,
        deadline: Instant,
    ) -> Result<SessionAuthority<'a>, StatusCode> {
        let publication = self.publication()?;
        if publication.generation == u64::MAX
            || !publication
                .current
                .as_ref()
                .is_some_and(|value| SharedDecoded::ptr_eq(&value.inner, &expected.inner))
        {
            return Err(StatusCode::BadSessionIdInvalid);
        }
        if Instant::now() >= deadline {
            return Err(StatusCode::BadTimeout);
        }
        Ok(SessionAuthority {
            _publication: publication,
        })
    }

    pub(crate) fn load(&self) -> Option<SessionIdentity> {
        self.publication().ok()?.current.clone()
    }

    /// Clone only a guarded handle; invoke the reader after releasing the publication lock.
    pub(crate) fn with_token<R>(
        &self,
        action: impl FnOnce(Option<&SessionAuthenticationToken>) -> R,
    ) -> R {
        let identity = self.load();
        action(identity.as_ref().map(SessionIdentity::authentication_token))
    }

    pub(crate) fn is_some(&self) -> bool {
        self.publication()
            .is_ok_and(|publication| publication.current.is_some())
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut publication) = self.publication() {
            publication.generation = publication.generation.saturating_add(1);
            let retired = publication.current.take();
            drop(publication);
            drop(retired);
        }
    }

    pub(crate) fn clear_if_current(&self, identity: &SessionIdentity) -> bool {
        let Ok(mut publication) = self.publication() else {
            return false;
        };
        if !publication
            .current
            .as_ref()
            .is_some_and(|value| SharedDecoded::ptr_eq(&value.inner, &identity.inner))
        {
            return false;
        }
        publication.generation = publication.generation.saturating_add(1);
        let retired = publication.current.take();
        drop(publication);
        drop(retired);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua_types::ByteString;

    #[test]
    fn identity_owner_counts_copies_and_shared_storage_until_final_observer_retires(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let id = NodeId::new(2, "会话".repeat(16));
        let raw_token = NodeId::new(2, ByteString::from(vec![0xa5; 256]));
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let token = SessionAuthenticationToken::new(&raw_token, &budget)?;
        let token_bytes = budget.used_bytes();
        let identity = SessionIdentity::new(&id, &token, &budget)?;
        assert_eq!(identity.session_id(), &id);
        assert_eq!(identity.authentication_token(), &token);
        let bytes = "会话".len() * 16 + token_bytes;
        assert_eq!(budget.used_bytes(), bytes);
        let observer = identity.clone();
        drop(identity);
        assert_eq!(budget.used_bytes(), bytes);
        let occupied = budget
            .reserve(budget.limit() - bytes)
            .ok_or("quota fill failed")?;
        assert!(matches!(
            SessionIdentity::new(&id, &token, &budget),
            Err(StatusCode::BadEncodingLimitsExceeded)
        ));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(occupied);
        drop(observer);
        assert_eq!(budget.used_bytes(), token_bytes);
        drop(SessionIdentity::new(&id, &token, &budget)?);
        assert_eq!(budget.used_bytes(), token_bytes);
        drop(token);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn identity_rejects_null_credentials_and_debug_never_exposes_either_identifier(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let id = NodeId::new(2, "PRIVATE-SESSION-ID");
        let token = SessionAuthenticationToken::new(&NodeId::new(2, "SECRET-AUTH-TOKEN"), &budget)?;
        let token_bytes = budget.used_bytes();
        for (id, token) in [
            (NodeId::null(), token.clone()),
            (id.clone(), SessionAuthenticationToken::default()),
        ] {
            assert!(matches!(
                SessionIdentity::new(&id, &token, &budget),
                Err(StatusCode::BadSessionIdInvalid)
            ));
            assert_eq!(budget.used_bytes(), token_bytes);
        }
        let identity = SessionIdentity::new(&id, &token, &budget)?;
        let rendered = format!("{identity:?}");
        assert!(!rendered.contains("PRIVATE-SESSION-ID"));
        assert!(!rendered.contains("SECRET-AUTH-TOKEN"));
        drop(identity);
        assert_eq!(budget.used_bytes(), token_bytes);
        drop(token);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn retired_creation_and_delayed_cleanup_cannot_replace_or_clear_a_newer_identity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let slot = SessionIdentitySlot::default();
        let first_generation = slot.begin_creation()?;
        let first = SessionIdentity::new(
            &NodeId::new(2, "first"),
            &SessionAuthenticationToken::from(11u32),
            &budget,
        )?;
        let old = first.clone();
        slot.clear();
        let mut prepared = false;
        assert!(matches!(
            slot.publish(first_generation, first, || {
                prepared = true;
                Ok(())
            }),
            Err(StatusCode::BadSessionIdInvalid)
        ));
        assert!(!prepared);
        assert!(slot.load().is_none());
        let current_generation = slot.begin_creation()?;
        let current = SessionIdentity::new(
            &NodeId::new(2, "current"),
            &SessionAuthenticationToken::from(22u32),
            &budget,
        )?;
        let observer = current.clone();
        slot.publish(current_generation, current, || Ok(()))?;
        assert!(!slot.clear_if_current(&old));
        assert_eq!(
            slot.load().ok_or("new identity lost")?.session_id(),
            observer.session_id()
        );
        slot.clear();
        assert!(slot.load().is_none());
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(old);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

// Safe test-only observation changes no production layout or destructor.
#[cfg(test)]
impl Drop for IdentityData {
    fn drop(&mut self) {
        retirement_tests::observe(std::ptr::from_ref(self) as usize);
    }
}

#[cfg(test)]
mod retirement_tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static RETIRED: Cell<usize> = const { Cell::new(0) };
    }
    pub(super) fn observe(address: usize) {
        let _ = RETIRED.try_with(|value| value.set(address));
    }

    #[test]
    fn native_identity_retires_actual_shared_block_before_payload_and_credit(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let identity = SessionIdentity::new(
            &NodeId::new(2, "identity"),
            &SessionAuthenticationToken::from(17),
            &budget,
        )?;
        let published = std::ptr::from_ref::<IdentityData>(&identity.inner) as usize;
        let bytes = budget.used_bytes();
        let observer = identity.clone();
        drop(identity);
        assert_eq!(budget.used_bytes(), bytes);
        RETIRED.with(|value| value.set(0));
        drop(observer);
        let retired = RETIRED.with(Cell::get);
        assert_ne!(retired, 0);
        assert_ne!(
            published, retired,
            "IdentityData was destroyed inside the still-live shared block"
        );
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

#[cfg(test)]
mod publication_retirement_tests {
    use super::*;
    use opcua_types::ByteString;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
    fn native_identity_credential_cas_and_reentrant_token_reader_preserve_original_authority(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let identity = SessionIdentity::new(
            &NodeId::new(2, "server"),
            &SessionAuthenticationToken::from(17u32),
            &budget,
        )?;
        let first = SessionCredentials::new(
            &ByteString::from([1u8; 32].as_slice()),
            &ByteString::null(),
            &budget,
        )?;
        identity.initialize_credentials(first.clone())?;
        assert_eq!(
            identity.initialize_credentials(first.clone()),
            Err(StatusCode::BadInvalidState)
        );
        let next = first.rotate(&ByteString::from([2u8; 32].as_slice()))?;
        identity.replace_credentials(&first, next)?;
        assert_eq!(
            identity.replace_credentials(
                &first,
                first.rotate(&ByteString::from([3u8; 32].as_slice()))?
            ),
            Err(StatusCode::BadInvalidState)
        );
        assert_eq!(identity.credentials()?.nonce(), &[2u8; 32]);
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let next = SessionCredentials::new(
            &ByteString::from([4u8; 32].as_slice()),
            &ByteString::null(),
            &foreign,
        )?;
        assert_eq!(
            identity.replace_credentials(&identity.credentials()?, next),
            Err(StatusCode::BadInvalidArgument)
        );
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let slot = SessionIdentitySlot::default();
        slot.publish(slot.begin_creation()?, identity.clone(), || Ok(()))?;
        slot.with_token(|token| {
            assert_eq!(token, Some(identity.authentication_token()));
            slot.clear();
            assert!(!slot.is_some());
            assert_eq!(token, Some(identity.authentication_token()));
        });
        drop(first);
        drop(identity);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_poisoned_publication_permanently_retires_authority_but_retains_live_observer(
    ) -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let identity = SessionIdentity::new(
            &NodeId::new(2, "server"),
            &SessionAuthenticationToken::from(17u32),
            &budget,
        )?;
        let slot = SessionIdentitySlot::default();
        slot.publish(slot.begin_creation()?, identity.clone(), || Ok(()))?;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let _ =
                slot.with_current::<()>(&identity, || panic!("injected cold publication failure"));
        }));
        assert!(outcome.is_err());
        assert!(slot.load().is_none());
        assert_eq!(slot.begin_creation(), Err(StatusCode::BadInternalError));
        assert!(!slot.clear_if_current(&identity));
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(identity);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
