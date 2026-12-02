pub mod owner {
    pub struct Token;
}

macro_rules! forward {
    () => {
        pub use crate::owner::Token as Old;
    };
}

pub mod legacy {
    forward!();
}
