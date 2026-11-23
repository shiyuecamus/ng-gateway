//! Pinned channel key bytes retire in place after their last actual observer.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_crypto::AesDerivedKeys;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    StatusCode,
};
use std::{fmt, ops::Deref, pin::Pin};

/// The private shared allocation cannot escape its original quota or expose a weak observer.
pub(crate) struct ChannelKeys {
    inner: SharedDecoded<Pin<Box<AesDerivedKeys>>>,
}

impl ChannelKeys {
    pub(super) fn new(value: AesDerivedKeys, budget: &ByteBudget) -> Result<Self, StatusCode> {
        let scope = DecodeScope::new(budget);
        scope
            .reserve_array::<AesDerivedKeys>(1)
            .map_err(|error| error.status())?;
        // The published secret bytes never move out of this admitted allocation.
        let value = Box::pin(value);
        Ok(Self {
            inner: SharedDecoded::from(scope.finish(value)),
        })
    }

    pub(super) fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        self.inner.is_admitted_by(budget)
    }
}

impl Clone for ChannelKeys {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl Deref for ChannelKeys {
    type Target = AesDerivedKeys;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl fmt::Debug for ChannelKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelKeys").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua_crypto::SecurityPolicy;
    use opcua_types::admission::Decoded;

    #[test]
    fn native_outbound_key_published_storage_survives_owned_extraction() -> Result<(), StatusCode> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let keys = SecurityPolicy::Basic256Sha256
            .make_secure_channel_keys(&[3; 32], &[4; 32])
            .map_err(|error| error.status())?;
        let owner = ChannelKeys::new(keys, &budget)?;
        let published = std::ptr::from_ref::<AesDerivedKeys>(&owner);
        let observer = owner.clone();
        drop(owner);
        assert_eq!(std::ptr::from_ref::<AesDerivedKeys>(&observer), published);
        let retained = Decoded::try_from(observer.inner).map_err(|error| error.status())?;
        assert_eq!(
            std::ptr::from_ref::<AesDerivedKeys>(retained.as_ref()),
            published,
            "published inline key must not move during admitted extraction"
        );
        assert_eq!(
            budget.used_bytes(),
            std::mem::size_of::<AesDerivedKeys>()
                + ByteBudget::control_bytes().expect("root layout")
        );
        drop(retained);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
