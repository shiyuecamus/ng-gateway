use super::{NamespaceBasis, NamespaceRules, NamespaceService, PresenceRules};
use crate::engineering::AssetDigest;

/// One applicability original may cover distinct services; cross-role or duplicate service owners cannot.
#[test]
fn shared_applicability_retains_one_role_without_permitting_owner_substitution() {
    let digest = |value| AssetDigest::from([value; 32]);
    let basis = NamespaceBasis {
        rules: NamespaceRules::Iec71Edition2,
        presence_rules: PresenceRules::Tr9010Edition1,
        data: vec![digest(3)],
        services: vec![
            NamespaceService {
                service: digest(4),
                applicability: digest(6),
                data: digest(3),
                primitives: vec![],
            },
            NamespaceService {
                service: digest(5),
                applicability: digest(6),
                data: digest(3),
                primitives: vec![],
            },
        ],
    };
    assert_eq!(basis.validate(digest(1), digest(2)), Ok(()));
    for (service, applicability) in [
        (digest(4), digest(6)),
        (digest(6), digest(7)),
        (digest(7), digest(4)),
        (digest(7), digest(3)),
    ] {
        let mut changed = basis.clone();
        changed.services[1].service = service;
        changed.services[1].applicability = applicability;
        assert!(changed.validate(digest(1), digest(2)).is_err());
    }
}
