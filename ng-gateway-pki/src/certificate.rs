// RFC4514 formatting attribution and license: ../RUSTCRYPTO-NAME-NOTICE
//! Borrowed certificate structure over the original admitted DER allocation.

use asn1_rs::{Any, Class, FromDer as _, GeneralizedTime, UtcTime};
use const_oid::db::{self, rfc5280};
use core::{
    error::Error as ErrorError,
    fmt::{Display, Formatter, Result as FmtResult, Write as _},
    iter::FusedIterator,
    str as core_str,
};
use der::{
    asn1::{
        AnyRef, BitStringRef, Ia5StringRef, ObjectIdentifier, OctetStringRef, PrintableStringRef,
        TeletexStringRef, UintRef, Utf8StringRef,
    },
    Decode, Error as DerError, Length, Reader, Sequence, SliceReader, Tag, TagNumber, Tagged,
};
use time::{Date, Month, PrimitiveDateTime, Time as TimeTime};
use x509_cert::{
    certificate::Version,
    spki::{AlgorithmIdentifierRef, SubjectPublicKeyInfoRef},
};

/// Fixed, secret-free structural error from the vetted borrowed DER decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error;
impl Display for Error {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("invalid canonical certificate structure")
    }
}
impl ErrorError for Error {}
impl From<DerError> for Error {
    fn from(_: DerError) -> Self {
        Self
    }
}

/// Bound duplicate-extension verification before its second borrowed scan.
const MAX_CERTIFICATE_EXTENSIONS: usize = 64;

/// Fixed stack fields borrow the certificate body instead of constructing an owned tree.
#[derive(Sequence)]
pub struct CertificateView<'a> {
    tbs: TbsView<'a>,
    algorithm: AlgorithmIdentifierRef<'a>,
    signature: BitStringRef<'a>,
}

/// The existing vetted DER decoder supplies canonical primitive and complete-value checks.
#[derive(Sequence)]
struct TbsView<'a> {
    #[asn1(context_specific = "0", default = "Default::default")]
    version: Version,
    serial_number: AnyRef<'a>,
    signature: AlgorithmIdentifierRef<'a>,
    issuer: AnyRef<'a>,
    validity: RawValidity<'a>,
    subject: AnyRef<'a>,
    public_key: SubjectPublicKeyInfoRef<'a>,
    #[asn1(context_specific = "1", tag_mode = "IMPLICIT", optional = "true")]
    issuer_unique_id: Option<BitStringRef<'a>>,
    #[asn1(context_specific = "2", tag_mode = "IMPLICIT", optional = "true")]
    subject_unique_id: Option<BitStringRef<'a>>,
    #[asn1(context_specific = "3", tag_mode = "EXPLICIT", optional = "true")]
    extensions: Option<AnyRef<'a>>,
}

/// Raw DER validity remains borrowed until its two fixed timestamps are validated.
#[derive(Sequence)]
struct RawValidity<'a> {
    not_before: AnyRef<'a>,
    not_after: AnyRef<'a>,
}

/// Signed canonical certificate time supports the complete RFC5280 UTC century range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    unix_seconds: i64,
}
impl Time {
    /// Signed Unix seconds preserve historical dates without an unsigned epoch fallback.
    pub fn timestamp(self) -> i64 {
        self.unix_seconds
    }
}
impl TryFrom<AnyRef<'_>> for Time {
    type Error = Error;
    fn try_from(value: AnyRef<'_>) -> Result<Self, Self::Error> {
        let bytes = value.value();
        let digits = match value.tag() {
            Tag::UtcTime => 12,
            Tag::GeneralizedTime => 14,
            _ => return Err(Error),
        };
        if bytes.len() != digits + 1
            || bytes.last() != Some(&b'Z')
            || !bytes[..digits].iter().all(u8::is_ascii_digit)
        {
            return Err(Error);
        }
        // Mature ASN1/time routines validate calendar ranges. Exact DER length,
        // seconds and UTC suffix are checked first because their BER parser is broader.
        let fields = match value.tag() {
            Tag::UtcTime => {
                let mut fields = UtcTime::from_bytes(bytes).map_err(|_| Error)?.0;
                // X.680's fixed UTC century mapping; calendar validation stays in time.
                fields.year += if fields.year >= 50 { 1900 } else { 2000 };
                fields
            }
            Tag::GeneralizedTime => GeneralizedTime::from_bytes(bytes).map_err(|_| Error)?.0,
            _ => return Err(Error),
        };
        let year = i32::try_from(fields.year).map_err(|_| Error)?;
        let month = Month::try_from(fields.month).map_err(|_| Error)?;
        let date = Date::from_calendar_date(year, month, fields.day).map_err(|_| Error)?;
        let clock =
            TimeTime::from_hms(fields.hour, fields.minute, fields.second).map_err(|_| Error)?;
        let date = PrimitiveDateTime::new(date, clock).assume_utc();
        Ok(Self {
            unix_seconds: date.unix_timestamp(),
        })
    }
}

/// Canonical validity facts do not make a trust, expiry or authorization decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Validity {
    /// Inclusive certificate start time, including dates before1970.
    pub not_before: Time,
    /// Inclusive certificate end time.
    pub not_after: Time,
}
impl TryFrom<&RawValidity<'_>> for Validity {
    type Error = Error;
    fn try_from(value: &RawValidity<'_>) -> Result<Self, Self::Error> {
        Ok(Self {
            not_before: Time::try_from(value.not_before)?,
            not_after: Time::try_from(value.not_after)?,
        })
    }
}

/// One borrowed attribute retains its original encoding and the established RFC4514 display.
pub struct NameAttribute<'a> {
    oid: ObjectIdentifier,
    value: Any<'a>,
    encoded_value: &'a [u8],
}

impl<'a> NameAttribute<'a> {
    /// Attribute type from the original canonical sequence.
    pub fn oid(&self) -> ObjectIdentifier {
        self.oid
    }

    /// Borrow the original tag and content for the consumer's actual display convention.
    pub fn value(&self) -> &Any<'a> {
        &self.value
    }

    /// Keep uncommon directory-string tags borrowed through the existing ASN1 decoder.
    fn parse(sequence: AnyRef<'a>) -> Result<Self, Error> {
        if sequence.tag() != Tag::Sequence {
            return Err(Error);
        }
        let mut fields = SliceReader::new(sequence.value())?;
        let oid = ObjectIdentifier::decode(&mut fields)?;
        let encoded_value = fields.read_slice(fields.remaining_len())?;
        let (rest, value) = Any::from_der(encoded_value).map_err(|_| Error)?;
        if !rest.is_empty() {
            return Err(Error);
        }
        if AnyRef::from_der(encoded_value).is_err() {
            // der0.7 omits these universal directory value tags. Its mature
            // Length decoder still enforces minimal definite length encoding;
            // ASN1's broader BER-compatible length acceptance must not replace it.
            if value.class() != Class::Universal
                || value.header.constructed()
                || !matches!(value.tag().0, 7 | 25 | 27 | 28)
                || value.header.raw_tag().is_none_or(|tag| tag.len() != 1)
            {
                return Err(Error);
            }
            let mut length_reader = SliceReader::new(&encoded_value[1..])?;
            let length = Length::decode(&mut length_reader)?;
            let _content = length_reader.read_slice(length)?;
            length_reader.finish(())?;
        }
        // Preserve the native parser's existing strict primitive checks. ASN1's
        // borrowed Any also supports the other directory tags omitted by der::Tag.
        match value.tag().0 {
            12 => {
                AnyRef::from_der(encoded_value)?.decode_as::<Utf8StringRef<'a>>()?;
            }
            19 => {
                AnyRef::from_der(encoded_value)?.decode_as::<PrintableStringRef<'a>>()?;
            }
            20 => {
                AnyRef::from_der(encoded_value)?.decode_as::<TeletexStringRef<'a>>()?;
            }
            22 => {
                AnyRef::from_der(encoded_value)?.decode_as::<Ia5StringRef<'a>>()?;
            }
            _ => {}
        }
        Ok(Self {
            oid,
            value,
            encoded_value,
        })
    }
}

/// Borrowed name keeps encoded RDN order and multi-valued SET boundaries.
pub struct Name<'a> {
    value: AnyRef<'a>,
}
impl<'a> Name<'a> {
    /// Iterate complete RDNs without a vector or an owned attribute tree.
    pub fn rdns(
        &self,
    ) -> Result<impl Iterator<Item = Result<RelativeDistinguishedName<'a>, Error>> + 'a, Error>
    {
        Ok(Values::new(self.value.value())?.map(|value| {
            let value = value?;
            if value.tag() != Tag::Set {
                return Err(Error);
            }
            Ok(RelativeDistinguishedName { value })
        }))
    }

    /// Locate the first encoded attribute of the requested type.
    pub fn attribute(&self, wanted: ObjectIdentifier) -> Result<NameAttribute<'a>, Error> {
        for rdn in self.rdns()? {
            for attribute in rdn?.attributes()? {
                let attribute = attribute?;
                if attribute.oid == wanted {
                    return Ok(attribute);
                }
            }
        }
        Err(Error)
    }
}

/// One encoded SET of attributes, independent of the consumer's name spelling.
pub struct RelativeDistinguishedName<'a> {
    value: AnyRef<'a>,
}
impl<'a> RelativeDistinguishedName<'a> {
    /// Decode each borrowed attribute with the existing canonical DER implementation.
    pub fn attributes(
        &self,
    ) -> Result<impl Iterator<Item = Result<NameAttribute<'a>, Error>> + 'a, Error> {
        Ok(Values::new(self.value.value())?.map(|value| NameAttribute::parse(value?)))
    }
}

/// Borrowed SAN projection preserves the existing preview's UTF-8 text handling.
pub enum GeneralName<'a> {
    /// Hostname text; the certificate parser does not make a hostname trust decision.
    DnsName(&'a str),
    /// Application URI text without normalization or an owned copy.
    Uri(&'a str),
    /// Exact IP octets; the consuming representation validates the address length.
    IpAddress(&'a [u8]),
    /// A different or unrepresentable GeneralName remains outside this projection.
    Other,
}

/// Original SAN payload can be projected repeatedly without owned entry storage.
#[derive(Clone, Copy)]
pub struct GeneralNames<'a> {
    bytes: &'a [u8],
}
impl<'a> GeneralNames<'a> {
    /// Iterate canonical context-specific values with fixed decoder state.
    pub fn iter(&self) -> Result<impl Iterator<Item = Result<GeneralName<'a>, Error>> + 'a, Error> {
        Ok(Values::new(self.bytes)?.map(|value| {
            let value = value?;
            match value.tag() {
                Tag::ContextSpecific {
                    number: TagNumber::N2,
                    ..
                } => Ok(core_str::from_utf8(value.value())
                    .map(GeneralName::DnsName)
                    .unwrap_or(GeneralName::Other)),
                Tag::ContextSpecific {
                    number: TagNumber::N6,
                    ..
                } => Ok(core_str::from_utf8(value.value())
                    .map(GeneralName::Uri)
                    .unwrap_or(GeneralName::Other)),
                Tag::ContextSpecific {
                    number: TagNumber::N7,
                    ..
                } => Ok(GeneralName::IpAddress(value.value())),
                Tag::ContextSpecific { .. } => Ok(GeneralName::Other),
                _ => Err(Error),
            }
        }))
    }
}

/// One fixed-state decoder drives all borrowed child sequences and fuses on failure.
struct Values<'a> {
    reader: SliceReader<'a>,
    failed: bool,
}
impl<'a> Values<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        Ok(Self {
            reader: SliceReader::new(bytes)?,
            failed: false,
        })
    }
}
impl<'a> Iterator for Values<'a> {
    type Item = Result<AnyRef<'a>, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.reader.is_finished() {
            return None;
        }
        let value = AnyRef::decode(&mut self.reader).map_err(Into::into);
        self.failed = value.is_err();
        Some(value)
    }
}
impl FusedIterator for Values<'_> {}

impl Display for NameAttribute<'_> {
    fn fmt(&self, out: &mut Formatter<'_>) -> FmtResult {
        let text = match self.value.tag().0 {
            12 | 19 | 20 | 22 => core_str::from_utf8(self.value.data).ok(),
            _ => None,
        };
        let key = db::DB
            .find_names_for_oid(self.oid)
            .min_by_key(|name| name.len());
        if let (Some(key), Some(text)) = (key, text) {
            for character in key.chars() {
                out.write_char(character.to_ascii_uppercase())?;
            }
            out.write_char('=')?;
            let mut characters = text.char_indices().peekable();
            while let Some((index, character)) = characters.next() {
                match character {
                    '#' if index == 0 => out.write_str("\\#")?,
                    ' ' if index == 0 || characters.peek().is_none() => out.write_str("\\ ")?,
                    '"' | '+' | ',' | ';' | '<' | '>' | '\\' => write!(out, "\\{character}")?,
                    '\x00'..='\x1f' | '\x7f' => write!(out, "\\{:02x}", character as u8)?,
                    _ => out.write_char(character)?,
                }
            }
        } else {
            write!(out, "{}=#", self.oid)?;
            for byte in self.encoded_value {
                write!(out, "{byte:02x}")?;
            }
        }
        Ok(())
    }
}

/// Validate names without copying RDN arrays, attribute values or their backing.
fn validate_name(name: AnyRef<'_>) -> Result<(), Error> {
    if name.tag() != Tag::Sequence {
        return Err(Error);
    }
    let mut rdns = SliceReader::new(name.value())?;
    while !rdns.is_finished() {
        let set = AnyRef::decode(&mut rdns)?;
        if set.tag() != Tag::Set {
            return Err(Error);
        }
        let mut attributes = SliceReader::new(set.value())?;
        let mut previous: Option<&[u8]> = None;
        while !attributes.is_finished() {
            let start = u32::from(attributes.position()) as usize;
            let attribute = AnyRef::decode(&mut attributes)?;
            let end = u32::from(attributes.position()) as usize;
            let encoded = set.value().get(start..end).ok_or(Error)?;
            if attribute.tag() != Tag::Sequence || previous.is_some_and(|value| value > encoded) {
                return Err(Error);
            }
            previous = Some(encoded);
            let _attribute = NameAttribute::parse(attribute)?;
        }
    }
    Ok(())
}

impl<'a> CertificateView<'a> {
    /// Borrow the exact DER INTEGER content, including any canonical sign-padding octet.
    pub fn serial(&self) -> &'a [u8] {
        self.tbs.serial_number.value()
    }

    /// Borrow the original subject RDN sequence.
    pub fn subject(&self) -> Name<'a> {
        Name {
            value: self.tbs.subject,
        }
    }

    /// Borrow the original issuer RDN sequence.
    pub fn issuer(&self) -> Name<'a> {
        Name {
            value: self.tbs.issuer,
        }
    }

    /// Borrow the validated subject public-key information without another native key or AST.
    pub fn public_key(&self) -> &SubjectPublicKeyInfoRef<'a> {
        &self.tbs.public_key
    }

    /// Borrow the canonical validity fields without allocating a timestamp representation.
    pub fn validity(&self) -> Result<Validity, Error> {
        Validity::try_from(&self.tbs.validity)
    }

    /// Parse a complete canonical certificate with fixed stack storage and borrowed fields.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let certificate = Self::from_der(bytes)?;
        if certificate.signature.as_bytes().is_none()
            || certificate
                .tbs
                .serial_number
                .decode_as::<UintRef<'a>>()?
                .as_bytes()
                .len()
                > 21
            || certificate.tbs.signature != certificate.algorithm
        {
            return Err(Error);
        }
        let _validity = certificate.validity()?;
        validate_name(certificate.tbs.issuer)?;
        validate_name(certificate.tbs.subject)?;
        if let Some(extensions) = certificate.tbs.extensions {
            if certificate.tbs.version != Version::V3 || extensions.tag() != Tag::Sequence {
                return Err(Error);
            }
            let mut reader = SliceReader::new(extensions.value())?;
            let mut extensions_seen = 0usize;
            while !reader.is_finished() {
                extensions_seen += 1;
                if extensions_seen > MAX_CERTIFICATE_EXTENSIONS {
                    return Err(Error);
                }
                let _extension = ExtensionView::decode(&mut reader)?;
            }
            let mut reader = SliceReader::new(extensions.value())?;
            while !reader.is_finished() {
                let extension = ExtensionView::decode(&mut reader)?;
                // A duplicate extension is invalid, including an unrecognized critical extension.
                let mut earlier = SliceReader::new(extensions.value())?;
                let mut count = 0usize;
                while !earlier.is_finished() {
                    if ExtensionView::decode(&mut earlier)?.oid == extension.oid {
                        count += 1;
                    }
                }
                if count != 1 {
                    return Err(Error);
                }
            }
        }
        Ok(certificate)
    }

    /// Borrow a uniquely present extension's exact OCTET STRING payload.
    pub fn extension(&self, oid: ObjectIdentifier) -> Result<Option<&'a [u8]>, Error> {
        let Some(sequence) = self.tbs.extensions else {
            return Ok(None);
        };
        let mut extensions = SliceReader::new(sequence.value())?;
        while !extensions.is_finished() {
            let extension = ExtensionView::decode(&mut extensions)?;
            if extension.oid == oid {
                return Ok(Some(extension.value.as_bytes()));
            }
        }
        Ok(None)
    }

    /// Iterate the existing SAN sequence without constructing its owned extension tree.
    pub fn subject_alternative_names(&self) -> Result<GeneralNames<'a>, Error> {
        let bytes = match self.extension(rfc5280::ID_CE_SUBJECT_ALT_NAME)? {
            Some(bytes) => {
                let value = AnyRef::from_der(bytes)?;
                if value.tag() != Tag::Sequence {
                    return Err(Error);
                }
                value.value()
            }
            None => &[],
        };
        Ok(GeneralNames { bytes })
    }
}

/// Borrow one canonical extension, including its mandatory default-omission rules.
#[derive(Sequence)]
struct ExtensionView<'a> {
    oid: ObjectIdentifier,
    #[asn1(default = "Default::default")]
    critical: bool,
    value: OctetStringRef<'a>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::const_oid::db::rfc4519;

    /// Iterator fields borrow exact original attributes and retain SET boundaries.
    #[test]
    fn names_keep_multi_value_boundaries_and_original_backing() -> Result<(), Error> {
        let encoded = &[
            0x30, 0x16, 0x31, 0x14, 0x30, 0x08, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x01, b'A',
            0x30, 0x08, 0x06, 0x03, 0x55, 0x04, 0x0a, 0x0c, 0x01, b'B',
        ];
        let raw = AnyRef::from_der(encoded)?;
        validate_name(raw)?;
        let name = Name { value: raw };
        let mut rdns = name.rdns()?;
        let rdn = rdns.next().ok_or(Error)??;
        assert!(rdns.next().is_none());
        let mut attributes = rdn.attributes()?;
        let first = attributes.next().ok_or(Error)??;
        let second = attributes.next().ok_or(Error)??;
        assert!(attributes.next().is_none());
        assert_eq!(first.oid(), rfc4519::COMMON_NAME);
        assert_eq!(first.value().data.as_ptr(), encoded[13..].as_ptr());
        assert_eq!(second.value().data, b"B");
        Ok(())
    }

    /// Less-common string tags use borrowed ASN1 fields while canonical DER lengths remain required.
    #[test]
    fn uncommon_directory_values_do_not_admit_ber_lengths() -> Result<(), Error> {
        for tag in [7, 25, 27, 28] {
            let mut encoded = [0x30, 0x08, 0x06, 0x03, 0x55, 0x04, 0x03, 0, 0x01, b'A'];
            encoded[7] = tag;
            let value = NameAttribute::parse(AnyRef::from_der(&encoded)?)?;
            assert_eq!(value.value().data.as_ptr(), encoded[9..].as_ptr());
            let mut overlong = [
                0x30, 0x09, 0x06, 0x03, 0x55, 0x04, 0x03, 0, 0x81, 0x01, b'A',
            ];
            overlong[7] = tag;
            assert!(NameAttribute::parse(AnyRef::from_der(&overlong)?).is_err());
        }
        Ok(())
    }

    /// Supported SAN projections borrow their payload, ignore invalid text and fuse malformed TLVs.
    #[test]
    fn general_names_borrow_and_preserve_projection_rules() -> Result<(), Error> {
        let encoded = [
            0x82, 0x01, b'x', 0x86, 0x02, 0xc3, 0xa9, 0x82, 0x01, 0xff, 0x87, 0x04, 127, 0, 0, 1,
            0x86, 0x05, b'x',
        ];
        let names = GeneralNames { bytes: &encoded };
        let mut names = names.iter()?;
        match names.next().ok_or(Error)?? {
            GeneralName::DnsName(value) => assert_eq!(value.as_ptr(), encoded[2..].as_ptr()),
            _ => return Err(Error),
        }
        assert!(matches!(names.next().ok_or(Error)??, GeneralName::Uri("é")));
        assert!(matches!(names.next().ok_or(Error)??, GeneralName::Other));
        assert!(matches!(
            names.next().ok_or(Error)??,
            GeneralName::IpAddress([127, 0, 0, 1])
        ));
        assert!(names.next().ok_or(Error)?.is_err());
        assert!(names.next().is_none());
        Ok(())
    }

    /// Preserve RFC5280's1950-2049 UTC mapping and validate the actual calendar.
    #[test]
    fn canonical_times_keep_signed_historical_and_century_facts() -> Result<(), Error> {
        let old = Time::try_from(AnyRef::new(Tag::UtcTime, b"600102000000Z")?)?;
        assert!(old.timestamp() < 0);
        let epoch = Time::try_from(AnyRef::new(Tag::UtcTime, b"700101000000Z")?)?;
        assert_eq!(epoch.timestamp(), 0);
        let leap = Time::try_from(AnyRef::new(Tag::UtcTime, b"000229000000Z")?)?;
        assert!(leap.timestamp() > 0);
        let future = Time::try_from(AnyRef::new(Tag::GeneralizedTime, b"21000101000000Z")?)?;
        assert!(future.timestamp() > leap.timestamp());
        Ok(())
    }

    /// BER offsets, omitted seconds, fractions and invalid days cannot weaken DER admission.
    #[test]
    fn noncanonical_or_invalid_certificate_times_are_refused() -> Result<(), Error> {
        for bytes in [
            b"6001020000Z".as_slice(),
            b"600102000000+0000",
            b"600102000000z",
            b"610229000000Z",
        ] {
            assert!(Time::try_from(AnyRef::new(Tag::UtcTime, bytes)?).is_err());
        }
        for bytes in [
            b"21000101000000.1Z".as_slice(),
            b"210001010000+0000",
            b"21000229000000Z",
        ] {
            assert!(Time::try_from(AnyRef::new(Tag::GeneralizedTime, bytes)?).is_err());
        }
        Ok(())
    }
}
