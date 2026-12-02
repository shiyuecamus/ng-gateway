#[inline(always)]
pub fn value() -> usize {
    3
}

#[cfg_attr(all(), cfg_attr(all(), inline(always,)))]
pub fn other() -> usize {
    4
}

#[inline]
pub fn ordinary() -> usize {
    5
}

#[inline(never)]
pub fn kept_frame() -> usize {
    6
}
