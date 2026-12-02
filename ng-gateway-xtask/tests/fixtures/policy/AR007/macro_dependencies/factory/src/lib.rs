pub struct Token;

#[macro_export]
macro_rules! define_payload {
    () => {
        pub const PAYLOAD: ::support::Payload = ::support::Payload;
    };
}

#[macro_export]
macro_rules! define_token {
    () => {
        pub const TOKEN: $crate::Token = $crate::Token;
    };
}
