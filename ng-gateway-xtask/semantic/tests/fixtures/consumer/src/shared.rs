//! One file reachable through two independent module identities.

pub fn resolved_from_parent() -> crate::shadow::Anchor {
    crate::shadow::Anchor
}
