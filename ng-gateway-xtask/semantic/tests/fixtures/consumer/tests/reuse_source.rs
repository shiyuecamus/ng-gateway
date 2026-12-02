#[path = "../src/compile_unit.rs"]
mod inside_integration;

#[test]
fn resolves_shared_source_from_an_independent_target() {
    assert_eq!(inside_integration::SHARED, 2);
}
