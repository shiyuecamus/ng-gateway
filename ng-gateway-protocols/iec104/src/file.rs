//! Native file-transfer facts borrow bounded segments; decoding never accesses a filesystem or grants transfer permission.
use crate::asdu::{Address, Elements, FixedPayload, Identifier, TypeId, IDENTIFIER_BYTES};
use crate::time::Full;

/// File layout validation preserves lengths and original fields instead of truncating or defaulting them.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("IEC104 type {0:?} is not a file object")]
    Type(TypeId),
    #[error(transparent)]
    Asdu(#[from] crate::asdu::Error),
    #[error("IEC104 file length {0} exceeds the24bit field")]
    Length(u32),
    #[error("IEC104 file value does not match {0:?}")]
    Object(TypeId),
    #[error("IEC104 output requires {required} bytes but only {available} are available")]
    Buffer { required: usize, available: usize },
}

/// LOF/LOS section length uses24bits but is a byte length, never an IOA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Length(u32);
impl TryFrom<u32> for Length {
    type Error = Error;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if value > 0x00ff_ffff {
            return Err(Error::Length(value));
        }
        Ok(Self(value))
    }
}
impl From<[u8; 3]> for Length {
    fn from(d: [u8; 3]) -> Self {
        Self(u32::from_le_bytes([d[0], d[1], d[2], 0]))
    }
}
impl From<Length> for u32 {
    fn from(value: Length) -> Self {
        value.0
    }
}
impl From<Length> for [u8; 3] {
    fn from(value: Length) -> Self {
        let d = value.0.to_le_bytes();
        [d[0], d[1], d[2]]
    }
}

/// FRQ/SRQ retain the complete octet; bit7 marks negative/not-ready, not an acknowledged transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadyQualifier(u8);
impl From<u8> for ReadyQualifier {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<ReadyQualifier> for u8 {
    fn from(value: ReadyQualifier) -> Self {
        value.0
    }
}
impl ReadyQualifier {
    /// Original bit7 being clear means positive/ready.
    pub fn ready(self) -> bool {
        self.0 & 0x80 == 0
    }
}

/// AFQ separates acknowledgement identity from its error nibble, while retaining unknown codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Acknowledgement(u8);
impl From<u8> for Acknowledgement {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<Acknowledgement> for u8 {
    fn from(value: Acknowledgement) -> Self {
        value.0
    }
}
impl Acknowledgement {
    /// Low four bits describe file/section positive/negative acknowledgement.
    pub fn kind(self) -> u8 {
        self.0 & 0x0f
    }
    /// High four bits retain the exact file-transfer error code.
    pub fn error(self) -> u8 {
        self.0 >> 4
    }
}

/// SOF keeps status, directory membership and transfer activity as separate original facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(u8);
impl From<u8> for Status {
    fn from(value: u8) -> Self {
        Self(value)
    }
}
impl From<Status> for u8 {
    fn from(value: Status) -> Self {
        value.0
    }
}
impl Status {
    /// Original low five status bits.
    pub fn status(self) -> u8 {
        self.0 & 0x1f
    }
    /// LFD identifies the final file of this directory listing.
    pub fn last_file(self) -> bool {
        self.0 & 0x20 != 0
    }
    /// FOR means the name refers to a subdirectory.
    pub fn subdirectory(self) -> bool {
        self.0 & 0x40 != 0
    }
    /// FA describes activity and cannot be interpreted as completion.
    pub fn transfer_active(self) -> bool {
        self.0 & 0x80 != 0
    }
}

/// QueryLog all-zero bounds explicitly request the start/end of the archive, not an invalid manufactured time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogBoundary(Option<Full>);
impl From<Full> for LogBoundary {
    fn from(value: Full) -> Self {
        Self((<[u8; 7]>::from(value) != [0; 7]).then_some(value))
    }
}
impl From<LogBoundary> for [u8; 7] {
    fn from(value: LogBoundary) -> Self {
        match value.0 {
            None => [0; 7],
            Some(time) => Self::from(time),
        }
    }
}
impl LogBoundary {
    /// None is the explicit unbounded archive edge; no source date is manufactured.
    pub fn time(self) -> Option<Full> {
        self.0
    }
}

/// Received file objects retain all payload bytes and do not imply a running download/upload service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Value<'a> {
    Ready {
        file_name: u16,
        length: Length,
        qualifier: ReadyQualifier,
    },
    SectionReady {
        file_name: u16,
        section: u8,
        length: Length,
        qualifier: ReadyQualifier,
    },
    CallSelect {
        file_name: u16,
        section: u8,
        qualifier: u8,
    },
    Last {
        file_name: u16,
        section: u8,
        qualifier: u8,
        checksum: u8,
    },
    Acknowledgement {
        file_name: u16,
        section: u8,
        qualifier: Acknowledgement,
    },
    Segment {
        file_name: u16,
        section: u8,
        data: &'a [u8],
    },
    Directory {
        file_name: u16,
        length: Length,
        status: Status,
        creation_time: Full,
    },
    QueryLog {
        file_name: u16,
        range_start: LogBoundary,
        range_stop: LogBoundary,
    },
}

/// An original file value retains its full information object address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Object<'a> {
    pub address: Address,
    pub value: Value<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Ready,
    SectionReady,
    CallSelect,
    Last,
    Acknowledgement,
    Segment,
    Directory,
    QueryLog,
}
impl TryFrom<TypeId> for Format {
    type Error = Error;
    fn try_from(value: TypeId) -> Result<Self, Self::Error> {
        match value {
            TypeId::F_FR_NA_1 => Ok(Self::Ready),
            TypeId::F_SR_NA_1 => Ok(Self::SectionReady),
            TypeId::F_SC_NA_1 => Ok(Self::CallSelect),
            TypeId::F_LS_NA_1 => Ok(Self::Last),
            TypeId::F_AF_NA_1 => Ok(Self::Acknowledgement),
            TypeId::F_SG_NA_1 => Ok(Self::Segment),
            TypeId::F_DR_TA_1 => Ok(Self::Directory),
            TypeId::F_SC_NB_1 => Ok(Self::QueryLog),
            _ => Err(Error::Type(value)),
        }
    }
}
impl Format {
    pub(crate) fn bytes(self) -> Option<usize> {
        (self != Self::Segment).then(|| self.element_bytes(0))
    }
    fn element_bytes(self, segment_length: usize) -> usize {
        match self {
            Self::Ready => 6,
            Self::SectionReady => 7,
            Self::CallSelect | Self::Acknowledgement => 4,
            Self::Last => 5,
            Self::Directory => 13,
            Self::QueryLog => 16,
            Self::Segment => 4 + segment_length,
        }
    }
    fn decode(self, d: &[u8]) -> Value<'_> {
        let file_name = u16::from_le_bytes([d[0], d[1]]);
        match self {
            Self::Ready => Value::Ready {
                file_name,
                length: Length::from([d[2], d[3], d[4]]),
                qualifier: ReadyQualifier::from(d[5]),
            },
            Self::SectionReady => Value::SectionReady {
                file_name,
                section: d[2],
                length: Length::from([d[3], d[4], d[5]]),
                qualifier: ReadyQualifier::from(d[6]),
            },
            Self::CallSelect => Value::CallSelect {
                file_name,
                section: d[2],
                qualifier: d[3],
            },
            Self::Last => Value::Last {
                file_name,
                section: d[2],
                qualifier: d[3],
                checksum: d[4],
            },
            Self::Acknowledgement => Value::Acknowledgement {
                file_name,
                section: d[2],
                qualifier: Acknowledgement::from(d[3]),
            },
            Self::Segment => Value::Segment {
                file_name,
                section: d[2],
                data: &d[4..],
            },
            Self::Directory => Value::Directory {
                file_name,
                length: Length::from([d[2], d[3], d[4]]),
                status: Status::from(d[5]),
                creation_time: Full::from([d[6], d[7], d[8], d[9], d[10], d[11], d[12]]),
            },
            Self::QueryLog => Value::QueryLog {
                file_name,
                range_start: LogBoundary::from(Full::from([
                    d[2], d[3], d[4], d[5], d[6], d[7], d[8],
                ])),
                range_stop: LogBoundary::from(Full::from([
                    d[9], d[10], d[11], d[12], d[13], d[14], d[15],
                ])),
            },
        }
    }
}

/// The APDU envelope leaves236 bytes for an exact single file segment under the fixed104 header.
pub const MAX_SEGMENT_BYTES: usize = crate::frame::MAX_DATA_BYTES - 4 - IDENTIFIER_BYTES - 3 - 4;

pub(crate) fn validate_segment(
    identifier: Identifier,
    payload: &[u8],
) -> Result<(), crate::asdu::Error> {
    if identifier.variable.sequence() || identifier.variable.count() != 1 || payload.len() < 7 {
        return Err(crate::asdu::Error::Payload);
    }
    let length = usize::from(payload[6]);
    if length > MAX_SEGMENT_BYTES || payload.len() != 7 + length {
        return Err(crate::asdu::Error::Payload);
    }
    Ok(())
}

impl Value<'_> {
    fn format(self) -> Format {
        match self {
            Self::Ready { .. } => Format::Ready,
            Self::SectionReady { .. } => Format::SectionReady,
            Self::CallSelect { .. } => Format::CallSelect,
            Self::Last { .. } => Format::Last,
            Self::Acknowledgement { .. } => Format::Acknowledgement,
            Self::Segment { .. } => Format::Segment,
            Self::Directory { .. } => Format::Directory,
            Self::QueryLog { .. } => Format::QueryLog,
        }
    }
    fn bytes(self) -> usize {
        self.format().element_bytes(match self {
            Self::Segment { data, .. } => data.len(),
            _ => 0,
        })
    }
    fn write(self, d: &mut [u8]) {
        let file_name = match self {
            Self::Ready { file_name, .. }
            | Self::SectionReady { file_name, .. }
            | Self::CallSelect { file_name, .. }
            | Self::Last { file_name, .. }
            | Self::Acknowledgement { file_name, .. }
            | Self::Segment { file_name, .. }
            | Self::Directory { file_name, .. }
            | Self::QueryLog { file_name, .. } => file_name,
        };
        d[..2].copy_from_slice(&file_name.to_le_bytes());
        match self {
            Self::Ready {
                length, qualifier, ..
            } => {
                d[2..5].copy_from_slice(&<[u8; 3]>::from(length));
                d[5] = u8::from(qualifier);
            }
            Self::SectionReady {
                section,
                length,
                qualifier,
                ..
            } => {
                d[2] = section;
                d[3..6].copy_from_slice(&<[u8; 3]>::from(length));
                d[6] = u8::from(qualifier);
            }
            Self::CallSelect {
                section, qualifier, ..
            } => {
                d[2] = section;
                d[3] = qualifier;
            }
            Self::Last {
                section,
                qualifier,
                checksum,
                ..
            } => {
                d[2] = section;
                d[3] = qualifier;
                d[4] = checksum;
            }
            Self::Acknowledgement {
                section, qualifier, ..
            } => {
                d[2] = section;
                d[3] = u8::from(qualifier);
            }
            Self::Segment { section, data, .. } => {
                d[2] = section;
                d[3] = data.len() as u8;
                d[4..].copy_from_slice(data);
            }
            Self::Directory {
                length,
                status,
                creation_time,
                ..
            } => {
                d[2..5].copy_from_slice(&<[u8; 3]>::from(length));
                d[5] = u8::from(status);
                d[6..13].copy_from_slice(&<[u8; 7]>::from(creation_time));
            }
            Self::QueryLog {
                range_start,
                range_stop,
                ..
            } => {
                d[2..9].copy_from_slice(&<[u8; 7]>::from(range_start));
                d[9..16].copy_from_slice(&<[u8; 7]>::from(range_stop));
            }
        }
    }
}

/// Complete file layout admission precedes yielding any fixed or borrowed variable object.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    identifier: Identifier,
    source: MessageSource<'a>,
}
#[derive(Clone, Copy, Debug)]
enum MessageSource<'a> {
    Fixed {
        payload: FixedPayload<'a>,
        format: Format,
    },
    Segment(Object<'a>),
}
impl<'a> TryFrom<(Identifier, &'a [u8])> for Message<'a> {
    type Error = Error;
    fn try_from((identifier, payload): (Identifier, &'a [u8])) -> Result<Self, Self::Error> {
        let format = Format::try_from(identifier.type_id)?;
        let source = if format == Format::Segment {
            identifier.validate_payload(payload)?;
            MessageSource::Segment(Object {
                address: Address::from([payload[0], payload[1], payload[2]]),
                value: format.decode(&payload[3..]),
            })
        } else {
            MessageSource::Fixed {
                payload: FixedPayload::try_from((identifier, payload))?,
                format,
            }
        };
        Ok(Self { identifier, source })
    }
}
impl Message<'_> {
    /// Original identity is retained independently of file service permissions.
    /// Return the original immutable ASDU identity without granting a service operation.
    pub fn identifier(self) -> Identifier {
        self.identifier
    }
}

/// Fixed address decoding and variable segment borrowing keep their native bounded representations.
pub struct Objects<'a> {
    source: ObjectSource<'a>,
}
enum ObjectSource<'a> {
    Fixed {
        elements: Elements<'a>,
        format: Format,
    },
    Segment(Option<Object<'a>>),
}
impl<'a> IntoIterator for Message<'a> {
    type Item = Object<'a>;
    type IntoIter = Objects<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Objects {
            source: match self.source {
                MessageSource::Fixed { payload, format } => ObjectSource::Fixed {
                    elements: payload.into_iter(),
                    format,
                },
                MessageSource::Segment(object) => ObjectSource::Segment(Some(object)),
            },
        }
    }
}
impl<'a> Iterator for Objects<'a> {
    type Item = Object<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.source {
            ObjectSource::Fixed { elements, format } => elements.next().map(|e| Object {
                address: e.address,
                value: format.decode(e.data),
            }),
            ObjectSource::Segment(object) => object.take(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.source {
            ObjectSource::Fixed { elements, .. } => elements.size_hint(),
            ObjectSource::Segment(object) => {
                let n = usize::from(object.is_some());
                (n, Some(n))
            }
        }
    }
}
impl ExactSizeIterator for Objects<'_> {}
impl std::iter::FusedIterator for Objects<'_> {}

/// Caller-owned serialization validates every object and byte budget before changing the output.
pub struct Encoding<'a> {
    pub identifier: Identifier,
    pub objects: &'a [Object<'a>],
}
impl Encoding<'_> {
    /// Admit the complete addressed native values before mutating any output byte.
    pub fn write(self, output: &mut [u8]) -> Result<usize, Error> {
        let format = Format::try_from(self.identifier.type_id)?;
        self.identifier
            .variable
            .validate_addresses(self.objects.iter().map(|o| o.address))?;
        if self.objects.iter().any(|o| o.value.format() != format) {
            return Err(Error::Object(self.identifier.type_id));
        }
        let body = if format == Format::Segment {
            if self.objects.len() != 1 || self.identifier.variable.sequence() {
                return Err(crate::asdu::Error::Payload.into());
            }
            let Value::Segment { data, .. } = self.objects[0].value else {
                return Err(Error::Object(self.identifier.type_id));
            };
            if data.len() > MAX_SEGMENT_BYTES {
                return Err(crate::asdu::Error::Payload.into());
            }
            3 + 4 + data.len()
        } else {
            self.identifier.payload_bytes()?
        };
        let required = IDENTIFIER_BYTES + body;
        if output.len() < required {
            return Err(Error::Buffer {
                required,
                available: output.len(),
            });
        }
        output[..IDENTIFIER_BYTES]
            .copy_from_slice(&<[u8; IDENTIFIER_BYTES]>::from(self.identifier));
        let mut offset = IDENTIFIER_BYTES;
        for (index, o) in self.objects.iter().enumerate() {
            if !self.identifier.variable.sequence() || index == 0 {
                output[offset..offset + 3].copy_from_slice(&<[u8; 3]>::from(o.address));
                offset += 3;
            }
            let width = o.value.bytes();
            o.value.write(&mut output[offset..offset + width]);
            offset += width;
        }
        Ok(required)
    }
}
