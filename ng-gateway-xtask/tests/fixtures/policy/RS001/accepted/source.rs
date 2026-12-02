#[cfg(any())]
use std::mem::size_of;
#[cfg(not(any()))]
use std::mem::size_of;

use ::std::mem::align_of;

mod nested {
    use super::{align_of, size_of};

    pub fn layout() -> (usize, usize) {
        (size_of::<u32>(), align_of::<u32>())
    }
}

pub fn layout() -> (usize, usize) {
    nested::layout()
}
