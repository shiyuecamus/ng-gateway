//! Pure native write values, original PDU bounds and complete echo qualification.

use std::borrow::Cow;
use tokio_modbus::{Request, Response};

/// Exactly one original payload/address space; contradictory optional payloads are impossible.
pub(crate) enum Data {
    /// 05H original single-coil value.
    Coil(bool),
    /// 06H original single-register value.
    Register(u16),
    /// 0FH complete original coil range.
    Coils(Vec<bool>),
    /// 10H complete original register range.
    Registers(Vec<u16>),
}
/// Original write request before selecting any native transport or SDK capability.
pub(crate) struct Write {
    /// Native zero-based starting address.
    pub address: u16,
    /// Complete original data/function variant.
    pub data: Data,
}
/// Original physical address space.
#[derive(Clone, Copy)]
pub(crate) enum Memory {
    Coils,
    HoldingRegisters,
}
/// Fully admitted original physical range.
pub(crate) struct Range {
    /// Original memory space.
    pub memory: Memory,
    /// Original address.
    pub start: u16,
    /// Wider exclusive end preserves address 65535 and detects overflow.
    pub end: u32,
}
/// Pure original request admission failure.
#[derive(Debug, thiserror::Error)]
#[error("Modbus write quantity or address exceeds its original function/PDU limits")]
pub(crate) struct Error;

impl Write {
    /// Qualify the complete original function, quantity and address before sending any prefix.
    pub fn range(&self) -> Result<Range, Error> {
        let (memory, quantity, maximum) = match &self.data {
            Data::Coil(_) => (Memory::Coils, 1, 1),
            Data::Register(_) => (Memory::HoldingRegisters, 1, 1),
            Data::Coils(values) => (Memory::Coils, values.len(), 1968),
            Data::Registers(values) => (Memory::HoldingRegisters, values.len(), 123),
        };
        if quantity == 0 || quantity > maximum || usize::from(self.address) + quantity > 65536 {
            return Err(Error);
        }
        Ok(Range {
            memory,
            start: self.address,
            end: u32::from(self.address) + quantity as u32,
        })
    }
    /// Borrow the complete native value without repacking ADUs or cloning request payloads.
    pub fn request(&self) -> Request<'_> {
        match &self.data {
            Data::Coil(value) => Request::WriteSingleCoil(self.address, *value),
            Data::Register(value) => Request::WriteSingleRegister(self.address, *value),
            Data::Coils(values) => Request::WriteMultipleCoils(self.address, Cow::Borrowed(values)),
            Data::Registers(values) => {
                Request::WriteMultipleRegisters(self.address, Cow::Borrowed(values))
            }
        }
    }
    /// Require the exact original function/address and value or quantity in release builds.
    pub fn matches(&self, response: &Response) -> bool {
        match (&self.data, response) {
            (Data::Coil(value), Response::WriteSingleCoil(address, echoed)) => {
                self.address == *address && value == echoed
            }
            (Data::Register(value), Response::WriteSingleRegister(address, echoed)) => {
                self.address == *address && value == echoed
            }
            (Data::Coils(values), Response::WriteMultipleCoils(address, quantity)) => {
                self.address == *address && values.len() == usize::from(*quantity)
            }
            (Data::Registers(values), Response::WriteMultipleRegisters(address, quantity)) => {
                self.address == *address && values.len() == usize::from(*quantity)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_echo_and_original_bounds_for_all_write_services() -> Result<(), Error> {
        let cases = [
            (
                Write {
                    address: 65535,
                    data: Data::Coil(true),
                },
                Response::WriteSingleCoil(65535, true),
            ),
            (
                Write {
                    address: 65535,
                    data: Data::Register(0x1234),
                },
                Response::WriteSingleRegister(65535, 0x1234),
            ),
            (
                Write {
                    address: u16::MAX - 1967,
                    data: Data::Coils(vec![true; 1968]),
                },
                Response::WriteMultipleCoils(u16::MAX - 1967, 1968),
            ),
            (
                Write {
                    address: u16::MAX - 122,
                    data: Data::Registers(vec![0x1234; 123]),
                },
                Response::WriteMultipleRegisters(u16::MAX - 122, 123),
            ),
        ];
        for (write, response) in cases {
            assert_eq!(write.range()?.end, 65536);
            assert!(write.matches(&response));
            assert!(!write.matches(&Response::WriteSingleRegister(0, 0)));
        }
        for invalid in [
            Write {
                address: 0,
                data: Data::Coils(vec![true; 1969]),
            },
            Write {
                address: 0,
                data: Data::Registers(vec![0; 124]),
            },
            Write {
                address: 65535,
                data: Data::Registers(vec![0; 2]),
            },
            Write {
                address: 0,
                data: Data::Registers(Vec::new()),
            },
        ] {
            assert!(invalid.range().is_err());
        }
        Ok(())
    }
}
