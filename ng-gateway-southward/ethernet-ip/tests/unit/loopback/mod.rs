//! One test-crate owner for fixtures shared by private implementation tests.
#[path = "../connection.rs"]
pub(crate) mod fixture;
#[path = "../../support/native.rs"]
pub(crate) mod native;
#[path = "../../support/wire.rs"]
pub(crate) mod wire;
