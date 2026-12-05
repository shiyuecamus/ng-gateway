use anyhow::Result as ContextResult;
use async_trait::async_trait;
use path_attributes::{test_body, TestBody};
use std::{
    io::{ErrorKind as StdIoErrorKind, Result as IoResult},
    time::Duration,
};

#[allow(non_snake_case)]
pub mod Projection {
    pub struct Item;
}

pub struct Fields {
    pub field: path_owner::backend::Builder,
    pub module_type: Projection::Item,
}

pub fn generic<Projection: super::positive::Projection>() -> Projection::Item {
    Projection::value()
}

#[async_trait]
pub trait AttributedModulePath {
    async fn load(&self) -> Projection::Item {
        let value: Projection::Item = Projection::Item;
        value
    }
}

pub fn io(input: IoResult<()>) -> ContextResult<Option<StdIoErrorKind>> {
    Ok(input.err().map(|error| error.kind()))
}

pub fn parameter() -> anyhow::Result<path_owner::backend::Builder> {
    let create = path_owner::backend::Builder::begin;
    Ok(create())
}

pub async fn inside_macro() {
    tokio::select! {
        _ = tokio::time::sleep(Duration::ZERO) => { let _ = Vec::<path_owner::backend::Builder>::new(); }
    };
}

macro_rules! object_input {
    ($($part:ident)::+) => {
        object_input_impl!($($part)::+);
    };
}

macro_rules! object_input_impl {
    ($input:path) => {
        pub fn forwarded_input(value: $input) -> $input {
            value
        }
    };
}

object_input!(path_owner::backend::Builder);

pub fn record_through_module() -> Option<u16> {
    record_input!(path_owner::backend::Packet::Receipt)
}

macro_rules! selects_test {
    () => {{
        #[cfg(not(test))]
        let value = 1_u8;
        #[cfg(test)]
        let value = 2_u8;
        if cfg!(test) {
            value + 1
        } else {
            value
        }
    }};
}

pub fn emitted_test_switch() -> u8 {
    selects_test!()
}

#[test_body]
pub struct Attribute;

#[derive(TestBody)]
pub struct Derived;

#[cfg(test)]
mod tests {
    use super::{forwarded_input, generated_attribute_body, record_through_module, Derived};
    use path_owner::backend::Builder;
    use std::io::ErrorKind as StdErrorKind;

    #[test]
    fn conditional_source_still_compiles() {
        let _ = std::io::ErrorKind::Other;
        assert_eq!(super::emitted_test_switch(), 3);
    }

    #[test]
    fn attributed_and_derived_bodies_switch_in_the_test_target() {
        assert_eq!(generated_attribute_body(), 2);
        assert_eq!(Derived::generated_derive_body(), 4);
    }

    #[test]
    fn a_nested_macro_keeps_the_original_type_binding() {
        let _ = forwarded_input(Builder::begin());
    }

    #[test]
    fn nested_record_uses_enum() {
        assert_eq!(record_through_module(), Some(17));
    }

    #[tokio::test]
    async fn attributed_macro_uses_qualified_variant() {
        let cause = StdErrorKind::TimedOut;
        assert!(matches!(cause, std::io::ErrorKind::TimedOut));
    }
}
