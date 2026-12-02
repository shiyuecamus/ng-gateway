use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
};

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Policy {
    pub enabled: bool,
}

impl Policy {
    pub fn fixture() -> Self {
        Self { enabled: true }
    }
}

pub fn standalone() -> Policy {
    Policy { enabled: true }
}

pub fn parallel_default() -> Policy {
    Policy::default()
}

pub fn external_owner() -> foreign::Policy {
    foreign::Policy { enabled: true }
}

pub struct Budget(pub usize);

pub fn tuple_factory() -> Budget {
    Budget(2)
}

pub enum Mode {
    Retry(usize),
    Manual,
}

pub fn enum_factory() -> Mode {
    Mode::Retry(3)
}

pub fn unit_factory() -> Mode {
    Mode::Manual
}

pub trait ApplicationDefault {
    fn default() -> Self;
}

impl ApplicationDefault for Mode {
    fn default() -> Self {
        Self::Retry(1)
    }
}

pub fn application_default() -> Mode {
    <Mode as ApplicationDefault>::default()
}

static RESERVED: AtomicUsize = AtomicUsize::new(0);

pub fn reserving() -> Policy {
    RESERVED.fetch_add(1, Ordering::Relaxed);
    Policy { enabled: true }
}

pub fn fallible() -> io::Result<Policy> {
    Err(io::ErrorKind::OutOfMemory.into())
}

pub fn generic<T: Default>() -> T {
    T::default()
}

#[cfg(test)]
mod tests {
    use super::{
        application_default, enum_factory, external_owner, fallible, generic, parallel_default,
        reserving, standalone, tuple_factory, unit_factory, Mode, Policy, RESERVED,
    };
    use std::{io::ErrorKind, sync::atomic::Ordering};

    #[test]
    fn semantic_differences_are_observable() {
        assert_eq!(standalone(), Policy::fixture());
        assert_eq!(parallel_default(), Policy::default());
        assert_ne!(standalone(), parallel_default());
        assert!(external_owner().enabled);
        assert_eq!(tuple_factory().0, 2);
        assert!(matches!(enum_factory(), Mode::Retry(3)));
        assert!(matches!(unit_factory(), Mode::Manual));
        assert!(matches!(application_default(), Mode::Retry(1)));
        assert_eq!(RESERVED.load(Ordering::Relaxed), 0);
        assert!(reserving().enabled);
        assert_eq!(RESERVED.load(Ordering::Relaxed), 1);
        let Err(error) = fallible() else {
            panic!("Native admission should fail");
        };
        assert_eq!(error.kind(), ErrorKind::OutOfMemory);
        assert_eq!(generic::<u8>(), 0);
    }
}
