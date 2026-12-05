//! Native device codes and address notation from Mitsubishi SH-080008-AB.

use crate::error::Error;
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    str::FromStr,
};

/// A wire address schema is independent of the outer 3E/4E frame family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addressing {
    /// A-compatible four-byte head and two-byte device code.
    Legacy,
    /// Q/L three-byte head and one-byte device code.
    Standard,
    /// iQ-R four-byte head and two-byte device code, subcommand2/3.
    Extended,
}

/// Native memory unit before command-specific transfer qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// One logical bit device.
    Bit,
    /// One sixteen-bit device.
    Word,
    /// One native double-word device; command counts still require explicit qualification.
    DoubleWord,
}

/// Native device-number notation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notation {
    /// Decimal device number.
    Decimal,
    /// Hexadecimal device number.
    Hex,
}

/// One actual protocol device kind; unsupported profile members never become zero codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Device {
    /// Native SM device.
    Sm,
    /// Native SD device.
    Sd,
    /// Native X device.
    X,
    /// Native Y device.
    Y,
    /// Native M device.
    M,
    /// Native L device.
    L,
    /// Native F device.
    F,
    /// Native V device.
    V,
    /// Native B device.
    B,
    /// Native D device.
    D,
    /// Native W device.
    W,
    /// Native TS device.
    Ts,
    /// Native TC device.
    Tc,
    /// Native TN device.
    Tn,
    /// Native LTS device.
    Lts,
    /// Native LTC device.
    Ltc,
    /// Native LTN device.
    Ltn,
    /// Native STS device.
    Sts,
    /// Native STC device.
    Stc,
    /// Native STN device.
    Stn,
    /// Native LSTS device.
    Lsts,
    /// Native LSTC device.
    Lstc,
    /// Native LSTN device.
    Lstn,
    /// Native CS device.
    Cs,
    /// Native CC device.
    Cc,
    /// Native CN device.
    Cn,
    /// Native LCS device.
    Lcs,
    /// Native LCC device.
    Lcc,
    /// Native LCN device.
    Lcn,
    /// Native SB device.
    Sb,
    /// Native SW device.
    Sw,
    /// Native S device.
    S,
    /// Native DX device.
    Dx,
    /// Native DY device.
    Dy,
    /// Native Z device.
    Z,
    /// Native LZ device.
    Lz,
    /// Native R device.
    R,
    /// Native ZR device.
    Zr,
    /// Native RD device.
    Rd,
}

impl Device {
    /// Complete audited device set for longest-prefix parsing.
    const ALL: &'static [Self] = &[
        Self::Lsts,
        Self::Lstc,
        Self::Lstn,
        Self::Lts,
        Self::Ltc,
        Self::Ltn,
        Self::Sts,
        Self::Stc,
        Self::Stn,
        Self::Lcs,
        Self::Lcc,
        Self::Lcn,
        Self::Sm,
        Self::Sd,
        Self::Ts,
        Self::Tc,
        Self::Tn,
        Self::Cs,
        Self::Cc,
        Self::Cn,
        Self::Sb,
        Self::Sw,
        Self::Dx,
        Self::Dy,
        Self::Lz,
        Self::Zr,
        Self::Rd,
        Self::X,
        Self::Y,
        Self::M,
        Self::L,
        Self::F,
        Self::V,
        Self::B,
        Self::D,
        Self::W,
        Self::S,
        Self::Z,
        Self::R,
    ];
    /// Original native symbol.
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Sm => "SM",
            Self::Sd => "SD",
            Self::X => "X",
            Self::Y => "Y",
            Self::M => "M",
            Self::L => "L",
            Self::F => "F",
            Self::V => "V",
            Self::B => "B",
            Self::D => "D",
            Self::W => "W",
            Self::Ts => "TS",
            Self::Tc => "TC",
            Self::Tn => "TN",
            Self::Lts => "LTS",
            Self::Ltc => "LTC",
            Self::Ltn => "LTN",
            Self::Sts => "STS",
            Self::Stc => "STC",
            Self::Stn => "STN",
            Self::Lsts => "LSTS",
            Self::Lstc => "LSTC",
            Self::Lstn => "LSTN",
            Self::Cs => "CS",
            Self::Cc => "CC",
            Self::Cn => "CN",
            Self::Lcs => "LCS",
            Self::Lcc => "LCC",
            Self::Lcn => "LCN",
            Self::Sb => "SB",
            Self::Sw => "SW",
            Self::S => "S",
            Self::Dx => "DX",
            Self::Dy => "DY",
            Self::Z => "Z",
            Self::Lz => "LZ",
            Self::R => "R",
            Self::Zr => "ZR",
            Self::Rd => "RD",
        }
    }
    /// Original native unit.
    pub fn unit(self) -> Unit {
        match self {
            Self::Sm => Unit::Bit,
            Self::Sd => Unit::Word,
            Self::X => Unit::Bit,
            Self::Y => Unit::Bit,
            Self::M => Unit::Bit,
            Self::L => Unit::Bit,
            Self::F => Unit::Bit,
            Self::V => Unit::Bit,
            Self::B => Unit::Bit,
            Self::D => Unit::Word,
            Self::W => Unit::Word,
            Self::Ts => Unit::Bit,
            Self::Tc => Unit::Bit,
            Self::Tn => Unit::Word,
            Self::Lts => Unit::Bit,
            Self::Ltc => Unit::Bit,
            Self::Ltn => Unit::DoubleWord,
            Self::Sts => Unit::Bit,
            Self::Stc => Unit::Bit,
            Self::Stn => Unit::Word,
            Self::Lsts => Unit::Bit,
            Self::Lstc => Unit::Bit,
            Self::Lstn => Unit::DoubleWord,
            Self::Cs => Unit::Bit,
            Self::Cc => Unit::Bit,
            Self::Cn => Unit::Word,
            Self::Lcs => Unit::Bit,
            Self::Lcc => Unit::Bit,
            Self::Lcn => Unit::DoubleWord,
            Self::Sb => Unit::Bit,
            Self::Sw => Unit::Word,
            Self::S => Unit::Bit,
            Self::Dx => Unit::Bit,
            Self::Dy => Unit::Bit,
            Self::Z => Unit::Word,
            Self::Lz => Unit::DoubleWord,
            Self::R => Unit::Word,
            Self::Zr => Unit::Word,
            Self::Rd => Unit::Word,
        }
    }
    /// Original native notation.
    pub fn notation(self) -> Notation {
        match self {
            Self::Sm => Notation::Decimal,
            Self::Sd => Notation::Decimal,
            Self::X => Notation::Hex,
            Self::Y => Notation::Hex,
            Self::M => Notation::Decimal,
            Self::L => Notation::Decimal,
            Self::F => Notation::Decimal,
            Self::V => Notation::Decimal,
            Self::B => Notation::Hex,
            Self::D => Notation::Decimal,
            Self::W => Notation::Hex,
            Self::Ts => Notation::Decimal,
            Self::Tc => Notation::Decimal,
            Self::Tn => Notation::Decimal,
            Self::Lts => Notation::Decimal,
            Self::Ltc => Notation::Decimal,
            Self::Ltn => Notation::Decimal,
            Self::Sts => Notation::Decimal,
            Self::Stc => Notation::Decimal,
            Self::Stn => Notation::Decimal,
            Self::Lsts => Notation::Decimal,
            Self::Lstc => Notation::Decimal,
            Self::Lstn => Notation::Decimal,
            Self::Cs => Notation::Decimal,
            Self::Cc => Notation::Decimal,
            Self::Cn => Notation::Decimal,
            Self::Lcs => Notation::Decimal,
            Self::Lcc => Notation::Decimal,
            Self::Lcn => Notation::Decimal,
            Self::Sb => Notation::Hex,
            Self::Sw => Notation::Hex,
            Self::S => Notation::Decimal,
            Self::Dx => Notation::Hex,
            Self::Dy => Notation::Hex,
            Self::Z => Notation::Decimal,
            Self::Lz => Notation::Decimal,
            Self::R => Notation::Decimal,
            Self::Zr => Notation::Hex,
            Self::Rd => Notation::Decimal,
        }
    }
    /// Resolve exact schema support and retain protocol code width.
    pub fn code(self, addressing: Addressing) -> Result<u16, Error> {
        match addressing {
            Addressing::Legacy => match self {
                Self::X => Ok(0x5820),
                Self::Y => Ok(0x5920),
                Self::M => Ok(0x4d20),
                Self::L => Ok(0x4d20),
                Self::F => Ok(0x4620),
                Self::B => Ok(0x4220),
                Self::D => Ok(0x4420),
                Self::W => Ok(0x5720),
                Self::Ts => Ok(0x5453),
                Self::Tc => Ok(0x5443),
                Self::Tn => Ok(0x544e),
                Self::Cs => Ok(0x4353),
                Self::Cc => Ok(0x4343),
                Self::Cn => Ok(0x434e),
                Self::S => Ok(0x4d20),
                _ => Err(Error::Unsupported {
                    feature: "device in legacy1E profile",
                }),
            },
            Addressing::Standard | Addressing::Extended => {
                if addressing == Addressing::Standard
                    && matches!(
                        self,
                        Self::Lts
                            | Self::Ltc
                            | Self::Ltn
                            | Self::Lsts
                            | Self::Lstc
                            | Self::Lstn
                            | Self::Lcs
                            | Self::Lcc
                            | Self::Lcn
                            | Self::Lz
                            | Self::Rd
                    )
                {
                    return Err(Error::Unsupported {
                        feature: "iQ-R-only device in standard profile",
                    });
                }
                Ok(match self {
                    Self::Sm => 0x0091,
                    Self::Sd => 0x00a9,
                    Self::X => 0x009c,
                    Self::Y => 0x009d,
                    Self::M => 0x0090,
                    Self::L => 0x0092,
                    Self::F => 0x0093,
                    Self::V => 0x0094,
                    Self::B => 0x00a0,
                    Self::D => 0x00a8,
                    Self::W => 0x00b4,
                    Self::Ts => 0x00c1,
                    Self::Tc => 0x00c0,
                    Self::Tn => 0x00c2,
                    Self::Lts => 0x0051,
                    Self::Ltc => 0x0050,
                    Self::Ltn => 0x0052,
                    Self::Sts => 0x00c7,
                    Self::Stc => 0x00c6,
                    Self::Stn => 0x00c8,
                    Self::Lsts => 0x0059,
                    Self::Lstc => 0x0058,
                    Self::Lstn => 0x005a,
                    Self::Cs => 0x00c4,
                    Self::Cc => 0x00c3,
                    Self::Cn => 0x00c5,
                    Self::Lcs => 0x0055,
                    Self::Lcc => 0x0054,
                    Self::Lcn => 0x0056,
                    Self::Sb => 0x00a1,
                    Self::Sw => 0x00b5,
                    Self::S => 0x0098,
                    Self::Dx => 0x00a2,
                    Self::Dy => 0x00a3,
                    Self::Z => 0x00cc,
                    Self::Lz => 0x0062,
                    Self::R => 0x00af,
                    Self::Zr => 0x00b0,
                    Self::Rd => 0x002c,
                })
            }
        }
    }

    /// L and S address the same actual M memory in the A-compatible protocol.
    pub fn canonical(self, addressing: Addressing) -> Self {
        if addressing == Addressing::Legacy && matches!(self, Self::L | Self::S) {
            Self::M
        } else {
            self
        }
    }
}

impl FromStr for Device {
    type Err = Error;
    fn from_str(input: &str) -> Result<Self, Error> {
        Self::ALL
            .iter()
            .copied()
            .find(|device| input.eq_ignore_ascii_case(device.symbol()))
            .ok_or(Error::Unsupported {
                feature: "device symbol",
            })
    }
}

impl Display for Device {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str(self.symbol())
    }
}

/// Native parsed address; database identifiers and point types never enter this object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Address {
    /// Actual device memory kind.
    pub device: Device,
    /// Device number, interpreted using its native decimal/hexadecimal notation.
    pub head: u32,
    /// Optional bit of a word device. Bit devices cannot carry another bit index.
    pub bit: Option<u8>,
}

impl FromStr for Address {
    type Err = Error;
    fn from_str(input: &str) -> Result<Self, Error> {
        let input = input.trim();
        if !input.is_ascii() {
            return Err(Error::Unsupported {
                feature: "non-ASCII device address",
            });
        }
        let device = Device::ALL
            .iter()
            .copied()
            .find(|device| {
                input
                    .get(..device.symbol().len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(device.symbol()))
            })
            .ok_or(Error::Unsupported {
                feature: "device address prefix",
            })?;
        let tail = &input[device.symbol().len()..];
        let (number, bit) = tail
            .split_once('.')
            .map_or((tail, None), |(number, bit)| (number, Some(bit)));
        if number.is_empty()
            || number.starts_with(['+', '-'])
            || number.bytes().any(|value| value.is_ascii_whitespace())
        {
            return Err(Error::Unsupported {
                feature: "device number syntax",
            });
        }
        let head = match device.notation() {
            Notation::Decimal => number.parse::<u32>(),
            Notation::Hex => u32::from_str_radix(number, 16),
        }
        .map_err(|_| Error::Unsupported {
            feature: "device number syntax",
        })?;
        let bit = bit
            .map(|bit| {
                bit.parse::<u8>().map_err(|_| Error::Unsupported {
                    feature: "word bit syntax",
                })
            })
            .transpose()?;
        if bit.is_some_and(|bit| bit > 15) || bit.is_some() && device.unit() != Unit::Word {
            return Err(Error::Unsupported {
                feature: "bit suffix on this memory unit",
            });
        }
        Ok(Self { device, head, bit })
    }
}

impl Address {
    /// Qualify the complete native span without truncating an address or saturating counts.
    pub fn qualify(self, addressing: Addressing, device_count: u32) -> Result<Self, Error> {
        self.device.code(addressing)?;
        if device_count == 0 {
            return Err(Error::Field {
                field: "device count",
                value: 0,
            });
        }
        let maximum = match addressing {
            Addressing::Standard => 1u64 << 24,
            Addressing::Legacy | Addressing::Extended => 1u64 << 32,
        };
        if u64::from(self.head) + u64::from(device_count) > maximum {
            return Err(Error::Field {
                field: "complete device span",
                value: u64::from(self.head),
            });
        }
        Ok(Self {
            device: self.device.canonical(addressing),
            ..self
        })
    }
}
