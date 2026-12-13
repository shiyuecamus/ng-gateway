//! Consumer with renamed and local same-named definitions.

use renamed::definition::wrapped as generic_adapter;
use renamed::definition::Status as _;
use shapes::emit_qualified_item;
use std::{cell::Cell, ops::Deref};

pub mod shadow {
    pub struct Anchor;

    impl Anchor {
        pub const CODE: u8 = 2;

        pub fn status(&self) -> u8 {
            2
        }
    }
}

#[path = "shared.rs"]
pub mod first_view;
#[path = "shared.rs"]
pub mod second_view;

#[cfg(feature = "extra-module")]
#[path = "shared.rs"]
pub mod third_view;

#[cfg(feature = "extra-module")]
pub mod only_with_feature {}

#[cfg(foundation_generated)]
include!(concat!(env!("OUT_DIR"), "/generated.rs"));

macro_rules! generated_export {
    () => {
        pub use crate::shadow::Anchor as Forbidden;
    };
}

macro_rules! nested_generated_export {
    () => {
        generated_export!();
    };
}

pub mod nested_adapter {
    nested_generated_export!();
}

pub mod adapter {
    generated_export!();
}

emit_qualified_item!();

pub fn independent() -> (renamed::definition::Anchor, crate::shadow::Anchor) {
    (renamed::definition::Anchor, crate::shadow::Anchor)
}

pub fn statuses() -> (u8, u8) {
    (
        renamed::definition::Anchor.status(),
        shadow::Anchor.status(),
    )
}

type Foreign = renamed::definition::Anchor;

pub type Nested = Option<(&'static Foreign, [crate::shadow::Anchor; 2])>;

pub type Projected<T> = Option<<T as renamed::definition::Select>::Output>;

pub fn projection_matches_concrete(value: Projected<Foreign>) -> Option<Foreign> {
    value
}

pub fn opaque_status() -> impl renamed::definition::Status + Copy {
    renamed::definition::Anchor
}

pub async fn async_status() -> impl renamed::definition::Status {
    renamed::definition::Anchor
}

pub type Dynamic<'a> = &'a (dyn renamed::definition::Status + Send);

pub type AutoOnly = &'static dyn Send;

macro_rules! import_size_of {
    () => {
        use std::mem::size_of;
    };
}

pub fn macro_import_in_block() -> usize {
    import_size_of!();
    size_of::<u8>()
}

#[shapes::expose_attribute]
pub const ATTRIBUTE_MARKER: u32 = 3;

#[derive(shapes::ExposeImport, shapes::NoAdditionalItems)]
pub struct DeriveMarker;

pub enum Primary {
    Ready,
}

pub enum Secondary {
    Ready,
}

pub fn scoped_items() -> (u8, u8, Primary, Secondary) {
    (
        renamed::definition::Anchor::CODE,
        shadow::Anchor::CODE,
        Primary::Ready,
        Secondary::Ready,
    )
}

pub type Concrete = <Foreign as renamed::definition::Select>::Output;

macro_rules! attributed_macro {
    () => {
        #[shapes::replace_fixture]
        pub fn removed_by_attribute() {
            intentionally_not_compiled!();
        }
    };
}

pub mod replacement {
    attributed_macro!();
}

pub mod attributed_method {
    #[shapes::expose_attribute]
    pub fn read_default(value: Option<u8>) -> u8 {
        value.unwrap_or(17)
    }
}

pub mod compile_unit;
pub mod left;
pub mod right;

#[cfg(target_os = "linux")]
pub mod linux_target_only {}

const _: [(); 0] = [(); left::body::WIDTH];
const _: [(); 4] = [(); right::body::WIDTH];

pub struct Marker(pub shadow::Anchor);

pub struct Counter(usize);

impl Counter {
    pub fn add(&self, value: usize) -> usize {
        self.0 + value
    }

    pub fn via_self(&self, value: usize) -> usize {
        self.add(value)
    }
}

pub fn via_parameter(counter: Counter, value: usize) -> usize {
    counter.add(value)
}

pub fn inferred_calls() -> (Option<shadow::Anchor>, Option<shadow::Anchor>, Marker) {
    let pointer: fn(shadow::Anchor) -> Option<shadow::Anchor> = generic_adapter;
    (
        generic_adapter(crate::shadow::Anchor),
        pointer(crate::shadow::Anchor),
        Marker(crate::shadow::Anchor),
    )
}

pub fn direct_forward(value: shadow::Anchor) -> Option<shadow::Anchor> {
    generic_adapter(value)
}

fn choose(left: usize, right: usize) -> usize {
    left.saturating_sub(right)
}

pub fn reordered_forward(left: usize, right: usize) -> usize {
    choose(right, left)
}

async fn async_identity(value: usize) -> usize {
    value
}

pub async fn tail_await(value: usize) -> usize {
    async_identity(value).await
}

fn text_bytes(value: &str) -> usize {
    value.len()
}

pub fn adjusted_forward(value: &String) -> usize {
    text_bytes(value)
}

pub fn with_owner(value: shadow::Anchor, owner: String) -> Option<shadow::Anchor> {
    let result = generic_adapter(value);
    drop(owner);
    result
}

fn bounded_bytes(bytes: &[u8], limit: &Counter, admitted: &bool) -> usize {
    if *admitted {
        bytes.len().min(limit.0)
    } else {
        0
    }
}

pub fn same_shared_forward(bytes: &[u8], limit: &Counter, admitted: &bool) -> usize {
    bounded_bytes(bytes, limit, admitted)
}

pub fn unsized_forward(bytes: &[u8; 3], limit: &Counter, admitted: &bool) -> usize {
    bounded_bytes(bytes, limit, admitted)
}

/// An overloaded dereference whose caller can observe its work.
pub struct ObservedText<'a> {
    value: &'a str,
    dereferences: &'a Cell<usize>,
}

impl Deref for ObservedText<'_> {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.dereferences.set(self.dereferences.get() + 1);
        self.value
    }
}

pub fn overloaded_forward(value: &ObservedText<'_>) -> usize {
    text_bytes(value)
}

#[cfg(test)]
mod tests {
    use super::{
        overloaded_forward, same_shared_forward, unsized_forward, Cell, Counter, ObservedText,
    };

    #[test]
    fn forwarding_adjustments_are_observable() {
        let limit = Counter(2);
        assert_eq!(same_shared_forward(b"abc", &limit, &true), 2);
        assert_eq!(same_shared_forward(b"abc", &limit, &false), 0);
        assert_eq!(unsized_forward(b"abc", &limit, &true), 2);

        let dereferences = Cell::new(0);
        let input = ObservedText {
            value: "callback",
            dereferences: &dereferences,
        };
        assert_eq!(overloaded_forward(&input), 8);
        assert_eq!(dereferences.get(), 1);
    }
}
