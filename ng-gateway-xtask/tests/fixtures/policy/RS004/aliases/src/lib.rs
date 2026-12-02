use self::{
    asynchronous::Handle,
    blocking::Handle as BlockingHandle,
    extension::Normalize as _,
    fixed::Item as I,
};

mod asynchronous {
    pub struct Handle;
}

mod blocking {
    pub struct Handle;
}

mod extension {
    pub trait Normalize {
        fn normalized(self) -> u8;
    }

    impl Normalize for u8 {
        fn normalized(self) -> u8 {
            self.min(10)
        }
    }
}

mod fixed {
    pub struct Item;
}

pub fn handles() -> (BlockingHandle, Handle) {
    (BlockingHandle, Handle)
}

pub fn bounded(value: u8) -> u8 {
    value.normalized()
}

pub fn tag() -> I {
    I
}

#[cfg(test)]
mod tests {
    use super::{bounded, handles, tag};

    #[test]
    fn calls_retained_behavior() {
        let _ = handles();
        assert_eq!(bounded(20), 10);
        let _ = tag();
    }
}
