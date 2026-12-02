pub fn generated_version() -> u8 {
    syntax_probe::version!()
}

#[cfg(all(unix, feature = "connect"))]
pub fn runtime_version() -> u8 {
    codec::version()
}

#[cfg(test)]
mod test {
    #[test]
    fn independent_fixture() {
        assert_eq!(fixture_runtime::VERSION, super::generated_version());
    }
}
