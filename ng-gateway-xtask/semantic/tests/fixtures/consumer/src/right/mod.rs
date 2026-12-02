pub struct LocalType(pub u32);

// This lexical macro binding reaches this module's body only when the feature is active.
#[cfg(feature = "extra-module")]
macro_rules! feature_only_binding {
    () => {
        1
    };
}

#[cfg(feature = "extra-module")]
const _: usize = feature_only_binding!();

#[path = "../context_binding.rs"]
pub mod body;
