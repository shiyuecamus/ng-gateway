pub mod backend {
    pub struct Builder;

    impl Builder {
        pub fn begin() -> Self {
            Self
        }
    }

    pub enum Packet<T> {
        Receipt { payload: T },
        Refused,
    }
}

#[macro_export]
macro_rules! safe_builder {
    () => {
        $crate::backend::Builder::begin()
    };
}
