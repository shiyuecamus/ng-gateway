use super::*;

#[test]
fn unit_only_source_can_import_the_parent_scope() {
    assert_eq!(value(), 5);
}
