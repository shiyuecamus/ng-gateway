pub fn version() -> u8 {
    runtime_alias::VERSION
}

/// Exercise a transitive dependency hidden behind a renamed crate.
#[cfg(feature = "measurement")]
pub fn sample() -> u8 {
    measurement::SAMPLE
}
