#[path = "../src/reused.rs"]
mod source;

mod helper {
    pub(super) const TEST_VALUE: usize = 5;
}

use helper::*;

#[test]
fn own_imports_do_not_change_the_library_context() {
    assert_eq!(source::value(), TEST_VALUE);
    assert_eq!(glob_origin::value(), 7);
}
