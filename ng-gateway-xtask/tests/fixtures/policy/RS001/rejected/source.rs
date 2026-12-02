use std::mem::size_of;
use {std::mem::align_of};

mod support {
    pub struct Tag;
}

pub fn layout() -> (usize, usize) {
    (size_of::<Tag>(), align_of::<Tag>())
}

use crate::support::Tag;
