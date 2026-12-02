pub fn quantity() -> usize {
    7
}

#[cfg(test)]
mod tests {
    use super::quantity;

    #[test]
    fn reads_quantity() {
        assert_eq!(quantity(), 7);
    }
}
