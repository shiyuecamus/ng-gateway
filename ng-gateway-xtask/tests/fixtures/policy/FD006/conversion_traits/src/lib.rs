use std::{num::{ParseIntError, TryFromIntError}, str::FromStr};

#[derive(Debug, PartialEq, Eq)]
pub struct Index(pub u64);

impl From<u64> for Index {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl FromStr for Index {
    type Err = ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Register(pub u8);

impl TryFrom<u64> for Register {
    type Error = TryFromIntError;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        u8::try_from(value).map(Self)
    }
}

pub fn wrap_index(value: u64) -> Index {
    Index::from(value)
}

pub fn wrap_into(value: u64) -> Index {
    value.into()
}

pub fn wrap_register(value: u64) -> Result<Register, TryFromIntError> {
    Register::try_from(value)
}

pub fn wrap_parse(value: &str) -> Result<Index, ParseIntError> {
    Index::from_str(value)
}

pub trait Projection {
    fn project(value: u64) -> Index;
}

pub struct Adapter;

impl Projection for Adapter {
    fn project(value: u64) -> Index {
        value.into()
    }
}

pub trait DomainConversion {
    fn from(value: u64) -> Self;
}

impl DomainConversion for Register {
    fn from(value: u64) -> Self {
        Self(value.saturating_add(2).min(u8::MAX.into()) as u8)
    }
}

pub fn wrap_domain(value: u64) -> Register {
    <Register as DomainConversion>::from(value)
}

pub fn apply_offset(value: u64, base: u64) -> Index {
    Index::from(value.saturating_add(base))
}

pub trait Reading {
    fn value(&self) -> u64;
}

impl Reading for Index {
    fn value(&self) -> u64 {
        self.0
    }
}

impl From<u64> for Box<Index> {
    fn from(value: u64) -> Self {
        Box::new(Index(value))
    }
}

pub fn erased_reading(value: u64) -> Box<dyn Reading> {
    Box::<Index>::from(value)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_offset, erased_reading, wrap_domain, wrap_index, wrap_into, wrap_parse,
        wrap_register, Adapter, Index, Projection, Register,
    };
    use std::num::IntErrorKind;

    #[test]
    fn observable_conversion_contracts() {
        assert_eq!(wrap_index(7), wrap_into(7));
        assert_eq!(Adapter::project(9), Index(9));
        assert_eq!(wrap_register(255), Ok(Register(255)));
        assert!(wrap_register(256).is_err());
        assert_eq!(wrap_parse("42"), Ok(Index(42)));
        let Err(error) = wrap_parse("broken") else {
            panic!("Invalid decimal must remain an error");
        };
        assert_eq!(error.kind(), &IntErrorKind::InvalidDigit);
        assert_eq!(wrap_domain(7), Register(9));
        assert_eq!(apply_offset(3, 8), Index(11));
        assert_eq!(erased_reading(6).value(), 6);
    }
}
