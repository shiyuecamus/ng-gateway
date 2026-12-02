//! Verify a live pointer passed through real test-attribute and expression macros.

#[tokio::test]
async fn forwarded_macro_preserves_source() {
    let value = 17_u32;
    let pointer = std::ptr::from_ref(&value);
    // SAFETY: The pointer refers to the live local value.
    ::core::assert_eq!(unsafe { pointer.read() }, value);
    macro_rules! omit_native_input {
        ($expression:expr) => {
            ()
        };
    }
    omit_native_input!(unsafe { pointer.read() });
}
