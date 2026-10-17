//! One test-crate owner for fixtures shared by private implementation tests.
#[path = "../../../../ng-gateway-sdk/tests/support/control_context.rs"]
pub(crate) mod control_context;
#[path = "fixture.rs"]
pub(crate) mod fixture;
#[path = "../support/native.rs"]
pub(crate) mod native;
#[path = "../support/wire.rs"]
pub(crate) mod wire;
