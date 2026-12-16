/// The production graph cannot acquire a measurement implementation.
pub fn value() -> u8 {
    9
}

#[cfg(feature = "profile")]
pub fn invalid_profile() -> u8 {
    profile::SAMPLE
}
