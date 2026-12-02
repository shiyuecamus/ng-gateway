//! Actual dependency definition path.

pub mod definition {
    #[derive(Clone, Copy)]
    pub struct Anchor;

    impl Anchor {
        pub const CODE: u8 = 1;
    }

    pub trait Status {
        fn status(&self) -> u8;
    }

    impl Status for Anchor {
        fn status(&self) -> u8 {
            1
        }
    }

    pub trait Select {
        type Output;
    }

    impl Select for Anchor {
        type Output = Anchor;
    }

    pub fn wrapped<T>(value: T) -> Option<T> {
        Some(value)
    }
}
