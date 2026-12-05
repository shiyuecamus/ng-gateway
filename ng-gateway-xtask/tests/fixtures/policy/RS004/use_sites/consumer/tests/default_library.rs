use path_consumer::{
    negative::{emitted_test_switch, generated_attribute_body, Derived},
    positive::sqlite,
};

#[test]
fn an_external_test_uses_the_default_library_body_and_exported_macro() {
    assert_eq!(emitted_test_switch(), 1);
    assert_eq!(generated_attribute_body(), 1);
    assert_eq!(Derived::generated_derive_body(), 3);
    let _ = sqlite();
}
