#[cfg(feature = "storage")]
pub fn projection_count() -> usize { database::read_count() }

#[cfg(not(feature = "storage"))]
pub fn projection_count() -> usize { 0 }
