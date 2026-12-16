/// A protocol reference must compute its own expected value.
#[cfg(not(feature = "engine"))]
pub fn reply() -> u8 {
    9
}

/// Negative case, deliberately computing through the product.
#[cfg(feature = "engine")]
pub fn reply() -> u8 {
    engine::value()
}
