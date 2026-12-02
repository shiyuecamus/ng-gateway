use crate::tokens::BOUND as BOUND;

mod tokens {
    pub const BOUND: usize = 8;
}

pub fn cap() -> usize {
    BOUND
}
