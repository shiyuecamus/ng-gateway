use super::{Projection, Reading};
use wire::{Error, Value};

pub(super) fn encode(input: Reading) -> Result<Value, Error> {
    wire::to_value(input)
}

pub(super) fn decode(payload: Value) -> Result<Projection, Error> {
    wire::from_value(payload)
}
