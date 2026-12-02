//! Safe callers with live local data, used to qualify macro input provenance.

pub fn active(value: &u32) -> String {
    let pointer = std::ptr::from_ref(value);
    // rs007:eq
    ::core::assert_eq!(unsafe { pointer.read() }, *value);
    // rs007:nested
    ::core::assert!(matches!(unsafe { pointer.read() }, read if read == *value));
    // rs007:format
    ::std::format!("{number}", number = unsafe { pointer.read() })
}

pub fn string_literal() -> String {
    // rs007:literal
    ::std::format!("unsafe {{ not_a_block() }}")
}

pub fn shadowed(value: &u32) -> bool {
    macro_rules! assert {
        ($expression:expr) => {
            true
        };
    }
    let pointer = std::ptr::from_ref(value);
    let _ = pointer;
    // rs007:shadow
    assert!(unsafe { pointer.read() } == *value)
}

macro_rules! read_local {
    ($pointer:expr) => {{
        // The fixture calls this only with a pointer to a live shared u32.
        unsafe { $pointer.read() }
    }};
}

pub fn generated(value: &u32) -> u32 {
    let pointer = std::ptr::from_ref(value);
    // rs007:generated
    read_local!(pointer)
}

#[cfg(feature = "alternate")]
pub fn alternate(value: &u32) {
    let pointer = std::ptr::from_ref(value);
    // rs007:feature
    ::core::assert!(unsafe { pointer.read() } == *value);
}

#[cfg(test)]
mod tests {
    #[test]
    fn runs_selected_calls() {
        assert_eq!(super::active(&7), "7");
        assert_eq!(super::string_literal(), "unsafe { not_a_block() }");
        assert!(super::shadowed(&7));
        assert_eq!(super::generated(&7), 7);
        #[cfg(feature = "alternate")]
        super::alternate(&7);

        let value = 11_u32;
        let pointer = std::ptr::from_ref(&value);
        // rs007:test
        ::core::assert_eq!(unsafe { pointer.read() }, 11);
    }
}

#[cfg(test)]
#[path = "attributed.rs"]
mod attributed_tests;
