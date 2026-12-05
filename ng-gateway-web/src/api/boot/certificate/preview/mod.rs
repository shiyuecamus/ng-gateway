//! Borrowed preview facts serialize directly into the caller's admitted JSON output.

mod oid;

use crate::response::{error::WebError, WebResult};
use base64::{
    display::Base64Display,
    engine::{general_purpose::STANDARD, GeneralPurpose},
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use ng_gateway_contracts::management::certificate::CertificatePreviewView;
use ng_gateway_domain::domain::capability::preview::CertificatePreviewContract;
use ng_gateway_pki::certificate::{
    CertificateView, GeneralName, GeneralNames, Name, NameAttribute,
};
use serde::{
    ser::{Error as SerializeError, SerializeSeq},
    Serialize, Serializer,
};
use sha2::{Digest, Sha256};
use std::{
    fmt::{self, Display, Formatter, Result as FmtResult, Write as _},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str as std_str,
};
/// All variable certificate data remains borrowed until the response has been serialized.
pub(in crate::api::boot) struct CertificatePreview<'a> {
    subject: Shown<NameDisplay<'a>>,
    issuer: Shown<NameDisplay<'a>>,
    serial: Shown<HexDisplay<'a>>,
    application_uris: SanDisplay<'a>,
    dns_names: SanDisplay<'a>,
    ip_addresses: SanDisplay<'a>,
    not_before: Shown<TimeDisplay>,
    not_after: Shown<TimeDisplay>,
    valid_now: bool,
    sha256_hex: Shown<DigestDisplay>,
    der_base64: Shown<Base64Display<'a, 'static, GeneralPurpose>>,
}

impl Serialize for CertificatePreview<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        CertificatePreviewView {
            subject: &self.subject.0,
            issuer: &self.issuer.0,
            serial: &self.serial.0,
            application_uris: &self.application_uris,
            dns_names: &self.dns_names,
            ip_addresses: &self.ip_addresses,
            not_before: &self.not_before.0,
            not_after: &self.not_after.0,
            valid_now: self.valid_now,
            sha256_hex: &self.sha256_hex.0,
            der_base64: &self.der_base64.0,
        }
        .serialize(serializer)
    }
}
impl<'a> CertificatePreview<'a> {
    /// Parse complete DER with the shared structural owner; no RDN/SAN/string tree is built.
    pub(in crate::api::boot) fn parse(der: &'a [u8]) -> WebResult<Self> {
        if der.is_empty() || der.len() > CertificatePreviewContract::MAX_DER_BYTES {
            return Err(invalid());
        }
        let certificate = CertificateView::parse(der).map_err(|_| invalid())?;
        let validity = certificate.validity().map_err(|_| invalid())?;
        let not_before =
            DateTime::from_timestamp(validity.not_before.timestamp(), 0).ok_or_else(invalid)?;
        let not_after =
            DateTime::from_timestamp(validity.not_after.timestamp(), 0).ok_or_else(invalid)?;
        let names = certificate
            .subject_alternative_names()
            .map_err(|_| invalid())?;
        // Validate the whole projected sequence before either counting or emitting JSON.
        for name in names.iter().map_err(|_| invalid())? {
            if let GeneralName::IpAddress(bytes) = name.map_err(|_| invalid())? {
                let _address = address(bytes)?;
            }
        }
        let now = Utc::now();
        Ok(Self {
            subject: Shown(NameDisplay::new(certificate.subject())?),
            issuer: Shown(NameDisplay::new(certificate.issuer())?),
            serial: Shown(HexDisplay {
                bytes: certificate.serial(),
                colon: true,
            }),
            application_uris: SanDisplay {
                names,
                kind: SanKind::Uri,
            },
            dns_names: SanDisplay {
                names,
                kind: SanKind::Dns,
            },
            ip_addresses: SanDisplay {
                names,
                kind: SanKind::Ip,
            },
            not_before: Shown(TimeDisplay(not_before)),
            not_after: Shown(TimeDisplay(not_after)),
            valid_now: not_before <= now && now <= not_after,
            sha256_hex: Shown(DigestDisplay(Sha256::digest(der).into())),
            der_base64: Shown(Base64Display::new(der, &STANDARD)),
        })
    }
}

/// The serializer streams Display into its existing output rather than calling to_string.
struct Shown<T>(T);
impl<T: Display> Serialize for Shown<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

/// Web's established whole-name spelling is distinct from native RFC4514 attribute display.
struct NameDisplay<'a> {
    name: Name<'a>,
    valid: bool,
}
impl<'a> NameDisplay<'a> {
    fn new(name: Name<'a>) -> WebResult<Self> {
        let mut valid = true;
        for rdn in name.rdns().map_err(|_| invalid())? {
            for attribute in rdn
                .map_err(|_| invalid())?
                .attributes()
                .map_err(|_| invalid())?
            {
                valid &= AttributeDisplay(attribute.map_err(|_| invalid())?).valid();
            }
        }
        Ok(Self { name, valid })
    }
}
impl Display for NameDisplay<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        if !self.valid {
            return output.write_str("<X509Error: Invalid X.509 name>");
        }
        let mut first_rdn = true;
        for rdn in self.name.rdns().map_err(|_| fmt::Error)? {
            let mut first_attribute = true;
            for attribute in rdn
                .map_err(|_| fmt::Error)?
                .attributes()
                .map_err(|_| fmt::Error)?
            {
                if first_attribute {
                    if !first_rdn {
                        output.write_str(", ")?;
                    }
                    first_rdn = false;
                    first_attribute = false;
                } else {
                    output.write_str(" + ")?;
                }
                AttributeDisplay(attribute.map_err(|_| fmt::Error)?).fmt(output)?;
            }
        }
        Ok(())
    }
}

/// Borrowed content preserves x509-parser's text, BMP and uppercase-content-hex conventions.
struct AttributeDisplay<'a>(NameAttribute<'a>);
impl AttributeDisplay<'_> {
    fn valid(&self) -> bool {
        let value = self.0.value();
        match value.tag().0 {
            7 | 12 | 18..=22 | 25..=27 => std_str::from_utf8(value.data).is_ok(),
            30 => char::decode_utf16(value.data.chunks(2).map(|bytes| {
                if bytes.len() == 2 {
                    u16::from_be_bytes([bytes[0], bytes[1]])
                } else {
                    u16::from(bytes[0])
                }
            }))
            .all(|character| character.is_ok()),
            _ => true,
        }
    }
}
impl Display for AttributeDisplay<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        let oid = self.0.oid();
        match oid::short_name(oid.as_bytes()) {
            Some(label) => output.write_str(label)?,
            // Oid's original Display allocates a dotted String. const-oid streams it directly.
            None => write!(output, "OID({oid})")?,
        }
        output.write_char('=')?;
        let value = self.0.value();
        match value.tag().0 {
            7 | 12 | 18..=22 | 25..=27 => {
                output.write_str(std_str::from_utf8(value.data).map_err(|_| fmt::Error)?)
            }
            30 => {
                for character in char::decode_utf16(value.data.chunks(2).map(|bytes| {
                    if bytes.len() == 2 {
                        u16::from_be_bytes([bytes[0], bytes[1]])
                    } else {
                        u16::from(bytes[0])
                    }
                })) {
                    output.write_char(character.map_err(|_| fmt::Error)?)?;
                }
                Ok(())
            }
            _ => {
                for byte in value.data {
                    write!(output, "{byte:02X}")?;
                }
                Ok(())
            }
        }
    }
}

/// Native-format timestamps keep the previous ASN1Time display without an owned date string.
struct TimeDisplay(DateTime<Utc>);
impl Display for TimeDisplay {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        write!(
            output,
            "{} {:2} {:02}:{:02}:{:02} {} +00:00",
            MONTHS[self.0.month0() as usize],
            self.0.day(),
            self.0.hour(),
            self.0.minute(),
            self.0.second(),
            self.0.year()
        )
    }
}

/// Stream serial or digest octets without intermediate encoded storage.
struct HexDisplay<'a> {
    bytes: &'a [u8],
    colon: bool,
}
impl Display for HexDisplay<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        for (index, byte) in self.bytes.iter().enumerate() {
            if self.colon && index != 0 {
                output.write_char(':')?;
            }
            write!(output, "{byte:02x}")?;
        }
        Ok(())
    }
}
/// Fixed digest storage is part of the stack preview value.
struct DigestDisplay([u8; 32]);
impl Display for DigestDisplay {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        HexDisplay {
            bytes: &self.0,
            colon: false,
        }
        .fmt(output)
    }
}

/// Each wire array selects its existing names without materializing an entry vector.
enum SanKind {
    Uri,
    Dns,
    Ip,
}
struct SanDisplay<'a> {
    names: GeneralNames<'a>,
    kind: SanKind,
}
impl Serialize for SanDisplay<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(None)?;
        for name in self.names.iter().map_err(SerializeError::custom)? {
            match (&self.kind, name.map_err(SerializeError::custom)?) {
                (SanKind::Uri, GeneralName::Uri(value))
                | (SanKind::Dns, GeneralName::DnsName(value)) => {
                    sequence.serialize_element(value)?
                }
                (SanKind::Ip, GeneralName::IpAddress(bytes)) => sequence
                    .serialize_element(&Shown(address(bytes).map_err(SerializeError::custom)?))?,
                _ => {}
            }
        }
        sequence.end()
    }
}

/// Fixed address conversion makes the same length decision as the previous preview.
fn address(bytes: &[u8]) -> WebResult<IpAddr> {
    match bytes.len() {
        4 => Ok(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).into()),
        16 => Ok(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).map_err(|_| invalid())?).into()),
        _ => Err(invalid()),
    }
}
fn invalid() -> WebError {
    WebError::BadRequest("Invalid X.509 certificate preview".into())
}
