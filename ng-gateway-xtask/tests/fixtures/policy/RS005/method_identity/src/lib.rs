use std::num::ParseIntError;

pub struct Sample(u8);

impl Sample {
    pub fn unwrap(self) -> u8 {
        self.0
    }
}

pub fn exposed_sample(value: u8) -> u8 {
    Sample(value).unwrap()
}

pub fn unguarded_parse(input: &str) -> u8 {
    input.parse::<u8>().unwrap()
}

pub fn required_value(input: Option<u8>) -> u8 {
    input.expect("fixture requires a value")
}

pub fn parse(input: &str) -> Result<u8, ParseIntError> {
    input.parse::<u8>()
}

pub fn optional_cap(input: Option<u8>) -> u8 {
    input.unwrap_or(32)
}

#[cfg(test)]
mod tests {
    use super::{exposed_sample, optional_cap, parse, required_value, unguarded_parse};
    use std::{num::IntErrorKind, panic};

    #[test]
    fn observed_failure_paths() {
        assert!(panic::catch_unwind(|| unguarded_parse("invalid")).is_err());
        assert!(panic::catch_unwind(|| required_value(None)).is_err());
        match parse("invalid") {
            Err(error) => assert_eq!(error.kind(), &IntErrorKind::InvalidDigit),
            Ok(value) => panic!("unexpected parsed value {value}"),
        }
        assert_eq!(optional_cap(None), 32);
        assert_eq!(optional_cap(Some(8)), 8);
        assert_eq!(exposed_sample(10), 10);
    }
}
