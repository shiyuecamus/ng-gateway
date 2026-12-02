use std::mem::size_of;

mod direct {
    use std::mem::size_of;

    pub fn bytes() -> usize {
        size_of::<u32>()
    }
}

pub fn bytes() -> usize {
    size_of::<u64>() + direct::bytes()
}

#[cfg(test)]
mod tests {
    use super::bytes;

    #[test]
    fn calculates_bytes() {
        assert_eq!(bytes(), 12);
    }
}
