// @generated is ordinary comment text.
use source::*;

mod source {
    pub(super) const BASE: usize = 5;
}

#[cfg(not(test))]
mod production_cfg {
    use self::source::{self as owner, *};

    mod source {
        pub(super) const OFFSET: usize = 2;

        pub(super) fn identity(value: usize) -> usize {
            value
        }
    }

    pub(super) fn offset() -> usize {
        owner::identity(OFFSET)
    }
}

#[cfg(not(test))]
pub fn value() -> usize {
    BASE + production_cfg::offset()
}

#[cfg(test)]
pub fn value() -> usize {
    BASE
}

#[cfg_attr(not(test), cfg(any()))]
#[cfg_attr(feature = "alternate", cfg(any()))]
mod test_probe {
    use super::*;

    #[test]
    fn sees_the_harness_view() {
        assert_eq!(value(), 5);
    }
}
