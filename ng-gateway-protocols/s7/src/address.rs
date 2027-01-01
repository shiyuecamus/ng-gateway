//! Deterministic address parsing; no runtime point, SDK value, or persistence dependency.

use crate::{
    error::Error,
    scalar::{Area, ScalarType},
    variable::Variable,
};
use std::{collections::BTreeMap, result::Result as GenericResult, str::FromStr};
type Result<T> = GenericResult<T, Error>;

const MAX_DB: u16 = 64_000;
const MAX_BIT: u8 = 7;
pub(crate) const BYTE_SPACE: u32 = 0x20_0000;

/// Strongly typed S7 address with pre-parsed fields for zero-cost reuse.
///
/// This new type avoids repeatedly parsing string addresses. It also provides
/// `FromStr` construction validates native textual syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    /// Parsed S7 memory area
    pub area: u8,
    /// Data block number when `area == DB`, else 0
    pub db_number: u16,
    /// Byte address within the area
    pub byte_address: u32,
    /// Bit index 0..=7 for bit-level access, else 0
    pub bit_index: u8,
    /// Transport size inferred from the textual form (Bit/Byte/Word/DWord...)
    pub transport_size: u8,
}

impl FromStr for Address {
    type Err = Error;
    fn from_str(input: &str) -> Result<Self> {
        let address = parse_s7_address(input)?;
        Variable::try_from(&address)?;
        Ok(address)
    }
}

/// Decimal Rust unsigned syntax, including a leading plus and leading zeros.
/// Match each possible first smaller digit and leave the suffix unrestricted.
fn decimal(maximum: u32, allow_zero: bool) -> String {
    let digits = maximum.to_string();
    let mut cases = vec![digits.clone()];
    if allow_zero {
        cases.push("0".into());
    }
    if digits.len() > 1 {
        cases.push(format!("[1-9][0-9]{{0,{}}}", digits.len() - 2));
    }
    for (i, byte) in digits.bytes().enumerate() {
        let low = u8::from(i == 0);
        let high = byte - b'0';
        if high > low {
            cases.push(format!(
                "{}[{low}-{}][0-9]{{{}}}",
                &digits[..i],
                high - 1,
                digits.len() - i - 1
            ));
        }
    }
    format!(r"\+?0*(?:{})", cases.join("|"))
}

impl Address {
    /// Export the native token vocabulary and complete element extents for
    /// editors that evaluate portable regular expressions without Rust flags.
    pub fn input_pattern() -> String {
        let mut widths = BTreeMap::<usize, Vec<String>>::new();
        let mut bit_tokens = Vec::new();
        for &(token, kind) in TOKENS {
            let spelling = token
                .chars()
                .map(|ch| format!("[{ch}{}]", ch.to_ascii_lowercase()))
                .collect::<String>();
            if kind == ScalarType::Bit {
                bit_tokens.push(spelling);
            } else {
                widths
                    .entry(kind.element_bytes())
                    .or_default()
                    .push(spelling);
            }
        }
        let byte = decimal(BYTE_SPACE - 1, true);
        let bit = decimal(u32::from(MAX_BIT), true);
        let block = decimal(u32::from(MAX_DB), false);
        let mut tails = vec![
            format!(r"(?:{})?{byte}\.{bit}", bit_tokens.join("|")),
            byte.clone(),
        ];
        for (width, tokens) in widths {
            let last = decimal(BYTE_SPACE - width as u32, true);
            tails.push(format!("(?:{}){last}", tokens.join("|")));
        }
        format!(
            r"^\s*(?:(?:[Dd][Bb]{block}\.(?:[Dd][Bb])?|[Dd][IiPp]|[LlIiQqMmVv])(?:{})|[TtCc]{byte})\s*$",
            tails.join("|")
        )
    }
}

// Longest-first to avoid prefix shadowing (e.g. DI vs D, DATETIME vs DATE vs DT)
const TOKENS: &[(&str, ScalarType)] = &[
    ("DATETIMELONG", ScalarType::DateTimeLong),
    ("DATETIME", ScalarType::DateTime),
    ("S5TIME", ScalarType::S5Time),
    ("WSTRING", ScalarType::WString),
    ("STRING", ScalarType::String),
    ("DINT", ScalarType::DInt),
    ("DWORD", ScalarType::DWord),
    ("DW", ScalarType::DWord),
    ("CHAR", ScalarType::Char),
    ("BYTE", ScalarType::Byte),
    ("WORD", ScalarType::Word),
    ("TIME", ScalarType::Time),
    ("DATE", ScalarType::Date),
    ("REAL", ScalarType::Real),
    ("TOD", ScalarType::TimeOfDay),
    ("BIT", ScalarType::Bit),
    ("DTL", ScalarType::DateTimeLong),
    ("DT", ScalarType::DateTime),
    ("DI", ScalarType::DInt),
    ("INT", ScalarType::Int),
    ("ST", ScalarType::S5Time),
    ("WS", ScalarType::WString),
    ("S", ScalarType::String),
    ("D", ScalarType::DWord),
    ("R", ScalarType::Real),
    ("C", ScalarType::Char),
    ("W", ScalarType::Word),
    ("B", ScalarType::Byte),
    ("I", ScalarType::Int),
    ("X", ScalarType::Bit),
    ("T", ScalarType::Time),
];

/// Match typed token prefixes for transport sizes in a longest-first manner.
/// Supports both short and long forms, e.g. "X"/"BIT", "B"/"BYTE", "C"/"CHAR",
/// "D"/"DW"/"DWORD", "DI"/"DINT", "I"/"INT", "W"/"WORD", "R/REAL", "T"/"TIME", "DATE",
/// "DT"/"DATETIME", "TOD", "ST"/"S5TIME", "S"/"STRING", "WS"/"WSTRING".
fn match_type_token(s: &str) -> Option<(ScalarType, &str)> {
    for (tok, ts) in TOKENS {
        if let Some(rest) = s.strip_prefix(tok) {
            return Some((*ts, rest));
        }
    }
    None
}

/// Parse a typed tail like "BYTE10" or bit form like "BIT6.3" into an `Address`.
/// - For Bit, requires explicit ".bit" component.
/// - For non-bit types, forbids any dot component.
fn parse_typed_spec(area: Area, dbn: u16, tail: &str) -> Result<Option<Address>> {
    if let Some((ts, rest)) = match_type_token(tail) {
        if matches!(ts, ScalarType::Bit) {
            let mut addr = rest.splitn(2, '.');
            let byte = addr
                .next()
                .ok_or(Error::Value("address syntax"))?
                .parse::<u32>()
                .map_err(|_| Error::Value("address syntax"))
                .and_then(check_byte)?;
            let bit = addr
                .next()
                .ok_or(Error::Value("address syntax"))?
                .parse::<u8>()
                .map_err(|_| Error::Value("address syntax"))
                .and_then(check_bit)?;
            return Ok(Some(Address {
                transport_size: ts as u8,
                db_number: if matches!(area, Area::DB) { dbn } else { 0 },
                area: area as u8,
                byte_address: byte,
                bit_index: bit,
            }));
        } else {
            if rest.contains('.') {
                return Err(Error::Value("address syntax"));
            }
            let byte = rest
                .parse::<u32>()
                .map_err(|_| Error::Value("address syntax"))
                .and_then(check_byte)?;
            return Ok(Some(Address {
                transport_size: ts as u8,
                db_number: if matches!(area, Area::DB) { dbn } else { 0 },
                area: area as u8,
                byte_address: byte,
                bit_index: 0,
            }));
        }
    }
    Ok(None)
}

/// Parse with unified strategy for most areas:
/// 1) Try typed spec via `parse_typed_spec`.
/// 2) Fallback to `byte.bit` as Bit, if a dot is present.
/// 3) Fallback to plain `byte` as Byte, if non-empty.
fn parse_typed_fallback(area: Area, dbn: u16, rest: &str) -> Result<Option<Address>> {
    if let Some(spec) = parse_typed_spec(area, dbn, rest)? {
        return Ok(Some(spec));
    }
    if let Some((byte_s, bit_s)) = rest.split_once('.') {
        let byte = byte_s
            .parse::<u32>()
            .map_err(|_| Error::Value("address syntax"))
            .and_then(check_byte)?;
        let bit = bit_s
            .parse::<u8>()
            .map_err(|_| Error::Value("address syntax"))
            .and_then(check_bit)?;
        return Ok(Some(Address {
            transport_size: ScalarType::Bit as u8,
            db_number: if matches!(area, Area::DB) { dbn } else { 0 },
            area: area as u8,
            byte_address: byte,
            bit_index: bit,
        }));
    }
    if !rest.is_empty() {
        let byte = rest
            .parse::<u32>()
            .map_err(|_| Error::Value("address syntax"))
            .and_then(check_byte)?;
        return Ok(Some(Address {
            transport_size: ScalarType::Byte as u8,
            db_number: if matches!(area, Area::DB) { dbn } else { 0 },
            area: area as u8,
            byte_address: byte,
            bit_index: 0,
        }));
    }
    Ok(None)
}

/// Parse an S7 address string like "DB1.DWORD0", "DB1.WORD0", "DB1.BYTE0",
/// or bit-level like "DB1.BIT0.2", and peripheral areas like "I0.0", "Q0.1", "M10.3".
/// Returns a `Address` with transport size, area, db number, byte address and bit index.
fn parse_s7_address(input: &str) -> Result<Address> {
    // Normalize and basic validation
    let s = input.trim().to_uppercase();
    if s.is_empty() {
        return Err(Error::Value("empty address"));
    }

    // Try DB area first
    if let Some(spec) = parse_db_area(&s)? {
        return Ok(spec);
    }

    // DI / L / DP areas (multi-char / special first)
    if let Some(spec) = parse_di_area(&s)? {
        return Ok(spec);
    }
    if let Some(spec) = parse_l_area(&s)? {
        return Ok(spec);
    }
    if let Some(spec) = parse_dp_area(&s)? {
        return Ok(spec);
    }

    // Timer / Counter
    if let Some(spec) = parse_timer_counter(&s)? {
        return Ok(spec);
    }

    // Short areas: I/Q/M/V
    if let Some(spec) = parse_short_area(&s)? {
        return Ok(spec);
    }

    Err(Error::Address(input.to_string()))
}

fn parse_db_area(s: &str) -> Result<Option<Address>> {
    if let Some(rest) = s.strip_prefix("DB") {
        let mut parts = rest.splitn(2, '.');
        let dbn = parts
            .next()
            .ok_or(Error::Value("address syntax"))?
            .parse::<u16>()
            .map_err(|_| Error::Value("address syntax"))
            .and_then(check_db)?;
        let tail = parts.next().ok_or(Error::Value("address syntax"))?;
        let tail = tail.strip_prefix("DB").unwrap_or(tail);
        // Prefer typed tokens like INT/WORD/REAL/etc.
        if let Some(spec) = parse_typed_fallback(Area::DB, dbn, tail)? {
            return Ok(Some(spec));
        }
        return Err(Error::Value("address syntax"));
    }
    Ok(None)
}

fn parse_di_area(s: &str) -> Result<Option<Address>> {
    if let Some(rest) = s.strip_prefix("DI") {
        return parse_typed_fallback(Area::DI, 0, rest);
    }
    Ok(None)
}

fn parse_l_area(s: &str) -> Result<Option<Address>> {
    if let Some(rest) = s.strip_prefix('L') {
        return parse_typed_fallback(Area::L, 0, rest);
    }
    Ok(None)
}

fn parse_dp_area(s: &str) -> Result<Option<Address>> {
    if let Some(rest) = s.strip_prefix("DP") {
        return parse_typed_fallback(Area::DP, 0, rest);
    }
    Ok(None)
}

fn parse_timer_counter(s: &str) -> Result<Option<Address>> {
    if let Some(rest) = s.strip_prefix('T') {
        let idx = rest
            .parse::<u32>()
            .map_err(|_| Error::Value("address syntax"))?;
        let idx = check_byte(idx)?;
        return Ok(Some(Address {
            transport_size: ScalarType::Timer as u8,
            db_number: 0,
            area: Area::T as u8,
            byte_address: idx,
            bit_index: 0,
        }));
    }
    if let Some(rest) = s.strip_prefix('C') {
        let idx = rest
            .parse::<u32>()
            .map_err(|_| Error::Value("address syntax"))?;
        let idx = check_byte(idx)?;
        return Ok(Some(Address {
            transport_size: ScalarType::Counter as u8,
            db_number: 0,
            area: Area::C as u8,
            byte_address: idx,
            bit_index: 0,
        }));
    }
    Ok(None)
}

fn parse_short_area(s: &str) -> Result<Option<Address>> {
    if !matches!(s.chars().next(), Some('I' | 'Q' | 'M' | 'V')) {
        return Ok(None);
    }
    let area = match &s[0..1] {
        "I" => Area::I,
        "Q" => Area::O,
        "M" => Area::M,
        "V" => Area::DB,
        _ => return Err(Error::Value("address syntax")),
    };
    parse_typed_fallback(area, if matches!(area, Area::DB) { 1 } else { 0 }, &s[1..])
}

// Small helpers
fn check_db(n: u16) -> Result<u16> {
    if (1..=MAX_DB).contains(&n) {
        Ok(n)
    } else {
        Err(Error::Address(format!("db out of range: {n}")))
    }
}

fn check_byte(n: u32) -> Result<u32> {
    if n < BYTE_SPACE {
        Ok(n)
    } else {
        Err(Error::Address(format!("byte out of range: {n}")))
    }
}

fn check_bit(n: u8) -> Result<u8> {
    if n <= MAX_BIT {
        Ok(n)
    } else {
        Err(Error::Address(format!("bit out of range: {n}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::scalar::{Area, ScalarType},
        parse_s7_address, Address,
    };

    /// Create a `S7VarSpec` from address string or panic with useful context.
    fn addr(input: &str) -> Address {
        match parse_s7_address(input) {
            Ok(s) => s,
            Err(e) => panic!("parse_s7_address failed for '{input}': {e:?}"),
        }
    }

    /// Full coverage for typed prefixes and their short aliases across DB/I/M/Q areas as required.
    #[test]
    fn parse_s7_addresses() {
        // Helper to assert one address quickly
        let assert_addr = |s: &str, ts: ScalarType, area: Area, db: u16, byte: u32, bit: u8| {
            let a = addr(s);
            assert_eq!(a.transport_size, ts as u8, "ts for {s}");
            assert_eq!(a.area, area as u8, "area for {s}");
            assert_eq!(a.db_number, db, "db for {s}");
            assert_eq!(a.byte_address, byte, "byte for {s}");
            assert_eq!(a.bit_index, bit, "bit for {s}");
        };

        // Bit: DB and short areas
        assert_addr("DB1.BIT1.1", ScalarType::Bit, Area::DB, 1, 1, 1);
        assert_addr("DB1.X1.1", ScalarType::Bit, Area::DB, 1, 1, 1);
        assert_addr("IX1.1", ScalarType::Bit, Area::I, 0, 1, 1);
        assert_addr("IBIT1.1", ScalarType::Bit, Area::I, 0, 1, 1);
        assert_addr("MX1.1", ScalarType::Bit, Area::M, 0, 1, 1);
        assert_addr("MBIT1.1", ScalarType::Bit, Area::M, 0, 1, 1);
        assert_addr("QX1.1", ScalarType::Bit, Area::O, 0, 1, 1);
        assert_addr("QBIT1.1", ScalarType::Bit, Area::O, 0, 1, 1);

        // Byte
        assert_addr("DB1.BYTE1", ScalarType::Byte, Area::DB, 1, 1, 0);
        assert_addr("IB1", ScalarType::Byte, Area::I, 0, 1, 0);
        assert_addr("IBYTE1", ScalarType::Byte, Area::I, 0, 1, 0);
        assert_addr("MB1", ScalarType::Byte, Area::M, 0, 1, 0);
        assert_addr("MBYTE1", ScalarType::Byte, Area::M, 0, 1, 0);
        assert_addr("QB1", ScalarType::Byte, Area::O, 0, 1, 0);
        assert_addr("QBYTE1", ScalarType::Byte, Area::O, 0, 1, 0);

        // Char
        assert_addr("DB1.C1", ScalarType::Char, Area::DB, 1, 1, 0);
        assert_addr("DB1.CHAR1", ScalarType::Char, Area::DB, 1, 1, 0);
        assert_addr("IC1", ScalarType::Char, Area::I, 0, 1, 0);
        assert_addr("ICHAR1", ScalarType::Char, Area::I, 0, 1, 0);
        assert_addr("MC1", ScalarType::Char, Area::M, 0, 1, 0);
        assert_addr("MCHAR1", ScalarType::Char, Area::M, 0, 1, 0);
        assert_addr("QC1", ScalarType::Char, Area::O, 0, 1, 0);
        assert_addr("QCHAR1", ScalarType::Char, Area::O, 0, 1, 0);

        // DWord
        assert_addr("DB1.DWORD1", ScalarType::DWord, Area::DB, 1, 1, 0);
        assert_addr("DB1.DW16", ScalarType::DWord, Area::DB, 1, 16, 0);
        assert_addr("IDWORD1", ScalarType::DWord, Area::I, 0, 1, 0);
        assert_addr("IDW16", ScalarType::DWord, Area::I, 0, 16, 0);
        assert_addr("MDWORD1", ScalarType::DWord, Area::M, 0, 1, 0);
        assert_addr("MDW16", ScalarType::DWord, Area::M, 0, 16, 0);
        assert_addr("QDWORD1", ScalarType::DWord, Area::O, 0, 1, 0);
        assert_addr("QDW16", ScalarType::DWord, Area::O, 0, 16, 0);

        // DInt
        assert_addr("DB1.DI1", ScalarType::DInt, Area::DB, 1, 1, 0);
        assert_addr("DB1.DINT1", ScalarType::DInt, Area::DB, 1, 1, 0);
        assert_addr("IDI1", ScalarType::DInt, Area::I, 0, 1, 0);
        assert_addr("IDINT1", ScalarType::DInt, Area::I, 0, 1, 0);
        assert_addr("MDI1", ScalarType::DInt, Area::M, 0, 1, 0);
        assert_addr("MDINT1", ScalarType::DInt, Area::M, 0, 1, 0);
        assert_addr("QDI1", ScalarType::DInt, Area::O, 0, 1, 0);
        assert_addr("QDINT1", ScalarType::DInt, Area::O, 0, 1, 0);

        // Int / Word
        assert_addr("DB1.I1", ScalarType::Int, Area::DB, 1, 1, 0);
        assert_addr("DB1.INT1", ScalarType::Int, Area::DB, 1, 1, 0);
        assert_addr("II1", ScalarType::Int, Area::I, 0, 1, 0);
        assert_addr("IINT1", ScalarType::Int, Area::I, 0, 1, 0);
        assert_addr("MI1", ScalarType::Int, Area::M, 0, 1, 0);
        assert_addr("MINT1", ScalarType::Int, Area::M, 0, 1, 0);
        assert_addr("QI1", ScalarType::Int, Area::O, 0, 1, 0);
        assert_addr("QINT1", ScalarType::Int, Area::O, 0, 1, 0);

        assert_addr("DB1.W1", ScalarType::Word, Area::DB, 1, 1, 0);
        assert_addr("DB1.WORD1", ScalarType::Word, Area::DB, 1, 1, 0);
        assert_addr("IW1", ScalarType::Word, Area::I, 0, 1, 0);
        assert_addr("IWORD1", ScalarType::Word, Area::I, 0, 1, 0);
        assert_addr("MW1", ScalarType::Word, Area::M, 0, 1, 0);
        assert_addr("MWORD1", ScalarType::Word, Area::M, 0, 1, 0);
        assert_addr("QW1", ScalarType::Word, Area::O, 0, 1, 0);
        assert_addr("QWORD1", ScalarType::Word, Area::O, 0, 1, 0);

        // Real
        assert_addr("DB1.REAL1", ScalarType::Real, Area::DB, 1, 1, 0);
        assert_addr("IREAL1", ScalarType::Real, Area::I, 0, 1, 0);
        assert_addr("MREAL1", ScalarType::Real, Area::M, 0, 1, 0);
        assert_addr("QREAL1", ScalarType::Real, Area::O, 0, 1, 0);

        // Time
        assert_addr("DB1.T1", ScalarType::Time, Area::DB, 1, 1, 0);
        assert_addr("DB1.TIME1", ScalarType::Time, Area::DB, 1, 1, 0);
        assert_addr("IT1", ScalarType::Time, Area::I, 0, 1, 0);
        assert_addr("ITIME1", ScalarType::Time, Area::I, 0, 1, 0);
        assert_addr("MT1", ScalarType::Time, Area::M, 0, 1, 0);
        assert_addr("MTIME1", ScalarType::Time, Area::M, 0, 1, 0);
        assert_addr("QT1", ScalarType::Time, Area::O, 0, 1, 0);
        assert_addr("QTIME1", ScalarType::Time, Area::O, 0, 1, 0);

        // Date
        assert_addr("DB1.DATE1", ScalarType::Date, Area::DB, 1, 1, 0);
        assert_addr("IDATE1", ScalarType::Date, Area::I, 0, 1, 0);
        assert_addr("MDATE1", ScalarType::Date, Area::M, 0, 1, 0);
        assert_addr("QDATE1", ScalarType::Date, Area::O, 0, 1, 0);

        // DateTime
        assert_addr("DB1.DT1", ScalarType::DateTime, Area::DB, 1, 1, 0);
        assert_addr("DB1.DATETIME1", ScalarType::DateTime, Area::DB, 1, 1, 0);
        assert_addr("IDT1", ScalarType::DateTime, Area::I, 0, 1, 0);
        assert_addr("IDATETIME1", ScalarType::DateTime, Area::I, 0, 1, 0);
        assert_addr("MDT1", ScalarType::DateTime, Area::M, 0, 1, 0);
        assert_addr("MDATETIME1", ScalarType::DateTime, Area::M, 0, 1, 0);
        assert_addr("QDT1", ScalarType::DateTime, Area::O, 0, 1, 0);
        assert_addr("QDATETIME1", ScalarType::DateTime, Area::O, 0, 1, 0);

        // TimeOfDay
        assert_addr("DB1.TOD1", ScalarType::TimeOfDay, Area::DB, 1, 1, 0);
        assert_addr("ITOD1", ScalarType::TimeOfDay, Area::I, 0, 1, 0);
        assert_addr("MTOD1", ScalarType::TimeOfDay, Area::M, 0, 1, 0);
        assert_addr("QTOD1", ScalarType::TimeOfDay, Area::O, 0, 1, 0);

        // S5Time
        assert_addr("DB1.ST1", ScalarType::S5Time, Area::DB, 1, 1, 0);
        assert_addr("DB1.S5TIME1", ScalarType::S5Time, Area::DB, 1, 1, 0);
        assert_addr("IST1", ScalarType::S5Time, Area::I, 0, 1, 0);
        assert_addr("IS5TIME1", ScalarType::S5Time, Area::I, 0, 1, 0);
        assert_addr("MST1", ScalarType::S5Time, Area::M, 0, 1, 0);
        assert_addr("MS5TIME1", ScalarType::S5Time, Area::M, 0, 1, 0);
        assert_addr("QST1", ScalarType::S5Time, Area::O, 0, 1, 0);
        assert_addr("QS5TIME1", ScalarType::S5Time, Area::O, 0, 1, 0);

        // String (mapped to String transport here)
        assert_addr("DB1.S1", ScalarType::String, Area::DB, 1, 1, 0);
        assert_addr("DB1.STRING1", ScalarType::String, Area::DB, 1, 1, 0);
        assert_addr("IS1", ScalarType::String, Area::I, 0, 1, 0);
        assert_addr("ISTRING1", ScalarType::String, Area::I, 0, 1, 0);
        assert_addr("MS1", ScalarType::String, Area::M, 0, 1, 0);
        assert_addr("MSTRING1", ScalarType::String, Area::M, 0, 1, 0);
        assert_addr("QS1", ScalarType::String, Area::O, 0, 1, 0);
        assert_addr("QSTRING1", ScalarType::String, Area::O, 0, 1, 0);

        assert_addr("DB1.WS1", ScalarType::WString, Area::DB, 1, 1, 0);
        assert_addr("DB1.WSTRING1", ScalarType::WString, Area::DB, 1, 1, 0);
        assert_addr("IWS1", ScalarType::WString, Area::I, 0, 1, 0);
        assert_addr("IWSTRING1", ScalarType::WString, Area::I, 0, 1, 0);
        assert_addr("MWS1", ScalarType::WString, Area::M, 0, 1, 0);
        assert_addr("MWSTRING1", ScalarType::WString, Area::M, 0, 1, 0);
        assert_addr("QWS1", ScalarType::WString, Area::O, 0, 1, 0);
        assert_addr("QWSTRING1", ScalarType::WString, Area::O, 0, 1, 0);

        // A few invalids
        assert!(parse_s7_address("").is_err());
        assert!(parse_s7_address("DB1.INT0.1").is_err()); // dot not allowed for non-bit
        assert!(parse_s7_address("QX1").is_err()); // bit requires .bit
        assert!(parse_s7_address("DB70000.BYTE1").is_err()); // db out of range
    }
}
