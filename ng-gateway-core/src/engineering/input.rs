//! Strict XML encoding normalization while retaining original asset identity.

use bytes::Bytes;
use ng_gateway_error::engineering::EngineeringError;
use ng_gateway_models::domain::engineering::{AssetSource, XmlEncoding};
use ng_gateway_sdk::engineering::{AssetDigest, NsdIdentity, NsdRole};
use ng_proto_iec61850::{
    engineering::Model,
    nsd,
    scl::{Document, Limits, Profile},
};
use quick_xml::{events::Event, Reader};
use sha2::{Digest, Sha256};
use std::str;

/// The real protocol-to-SDK adapter borrows one complete original identity owner.
pub(super) struct NamespaceFacts<'a>(pub &'a nsd::Identity);

impl From<NamespaceFacts<'_>> for NsdIdentity {
    /// Convert exact original facts without assigning a namespace to applicability files.
    fn from(value: NamespaceFacts<'_>) -> Self {
        match value.0 {
            nsd::Identity::Data(data) => {
                let component = &data.component;
                Self::Data {
                    namespace: component.namespace.id.to_string(),
                    namespace_type: data.purpose.map(|purpose| purpose.to_string()),
                    version: component.namespace.version,
                    revision: component.namespace.revision,
                    release: component.release,
                    publication_stage: component.publication_stage.to_string(),
                }
            }
            nsd::Identity::Service(component) => Self::Service {
                namespace: component.namespace.id.to_string(),
                version: component.namespace.version,
                revision: component.namespace.revision,
                release: component.release,
                publication_stage: component.publication_stage.to_string(),
            },
            nsd::Identity::Applicability(application) => Self::Applicability {
                version: application.version,
                date: application.date.to_string(),
            },
        }
    }
}

/// An immutable source owns bytes and one validated provenance variant.
pub(super) struct Source {
    pub original: Bytes,
    pub digest: AssetDigest,
    kind: ParsedSource,
}
enum ParsedSource {
    /// Opaque document bytes have no parser, execution path or compiled graph.
    Document,
    Scl {
        canonical: Option<Vec<u8>>,
        encoding: XmlEncoding,
        profile: Profile,
    },
    Mms {
        metadata: AssetSource,
    },
    /// Exact namespace facts accompany a separate NSD graph, never a server Model.
    Nsd {
        metadata: AssetSource,
    },
}

impl Source {
    /// Admit exact supporting bytes without claiming content, edition or model verification.
    pub fn document(original: Bytes, limits: Limits) -> Result<Self, EngineeringError> {
        if original.is_empty() || original.len() > limits.max_input_bytes {
            return Err(EngineeringError::Capacity("supporting document bytes"));
        }
        let digest = AssetDigest::from(<[u8; 32]>::from(Sha256::digest(&original)));
        Ok(Self {
            original,
            digest,
            kind: ParsedSource::Document,
        })
    }
    /// Reject byte/encoding contradictions before starting any external validator.
    pub fn parse_scl(original: Bytes, limits: Limits) -> Result<Self, EngineeringError> {
        if original.is_empty() || original.len() > limits.max_input_bytes {
            return Err(EngineeringError::Capacity("original XML bytes"));
        }
        let digest = AssetDigest::from(<[u8; 32]>::from(Sha256::digest(&original)));
        let (encoding, offset, explicit_endianness) = if original.starts_with(&[0xff, 0xfe]) {
            (XmlEncoding::Utf16Le, 2, false)
        } else if original.starts_with(&[0xfe, 0xff]) {
            (XmlEncoding::Utf16Be, 2, false)
        } else if original.starts_with(&[b'<', 0, b'?', 0]) {
            (XmlEncoding::Utf16Le, 0, true)
        } else if original.starts_with(&[0, b'<', 0, b'?']) {
            (XmlEncoding::Utf16Be, 0, true)
        } else {
            (XmlEncoding::Utf8, 0, false)
        };
        let canonical = if encoding == XmlEncoding::Utf8 {
            None
        } else {
            let encoded = &original[offset..];
            if !encoded.len().is_multiple_of(2) {
                return Err(EngineeringError::InvalidInput(
                    "UTF-16 source has an incomplete code unit".into(),
                ));
            }
            let units = encoded.chunks_exact(2).map(|bytes| {
                let pair = [bytes[0], bytes[1]];
                if encoding == XmlEncoding::Utf16Le {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            });
            let mut decoded = String::new();
            decoded
                .try_reserve_exact(encoded.len().min(limits.max_input_bytes))
                .map_err(|_| EngineeringError::Capacity("canonical XML allocation"))?;
            for character in char::decode_utf16(units) {
                let character = character.map_err(|_| {
                    EngineeringError::InvalidInput("UTF-16 source has an unpaired surrogate".into())
                })?;
                if decoded.len().saturating_add(character.len_utf8()) > limits.max_input_bytes {
                    return Err(EngineeringError::Capacity("canonical UTF-8 XML bytes"));
                }
                decoded.push(character);
            }
            Some(canonical_declaration(decoded, encoding, explicit_endianness)?.into_bytes())
        };
        let parsing_bytes = canonical.as_deref().unwrap_or(&original);
        let profile = Document::parse(parsing_bytes, limits)
            .map_err(protocol_error)?
            .profile();
        Ok(Self {
            original,
            digest,
            kind: ParsedSource::Scl {
                canonical,
                encoding,
                profile,
            },
        })
    }
    /// Only the capture worker and digest-verified catalog replay use this constructor.
    pub fn parse_mms(
        original: Bytes,
        metadata: AssetSource,
        limits: Limits,
    ) -> Result<Self, EngineeringError> {
        if original.is_empty()
            || original.len() > limits.max_input_bytes
            || !matches!(metadata, AssetSource::Mms { .. })
        {
            return Err(EngineeringError::Integrity(
                "invalid observed source kind or size",
            ));
        }
        metadata.validate()?;
        let digest = AssetDigest::from(<[u8; 32]>::from(Sha256::digest(&original)));
        Ok(Self {
            original,
            digest,
            kind: ParsedSource::Mms { metadata },
        })
    }
    /// Move one complete immutable namespace and its source provenance out of bounded parsing.
    pub fn parse_nsd(
        original: Bytes,
        role: NsdRole,
        limits: nsd::Limits,
        checkpoint: &mut dyn FnMut() -> Result<(), nsd::Error>,
    ) -> Result<(Self, nsd::Document), EngineeringError> {
        let kernel_role = match role {
            NsdRole::Data => nsd::Role::Data,
            NsdRole::Service => nsd::Role::Service,
            NsdRole::Applicability => nsd::Role::Applicability,
        };
        let namespace =
            nsd::Document::parse(&original, kernel_role, limits, checkpoint).map_err(|error| {
                EngineeringError::InvalidInput(diagnostic(&error.to_string(), 4096))
            })?;
        let metadata = AssetSource::Nsd {
            schema: namespace.format().identifier().into(),
            identity: NsdIdentity::from(NamespaceFacts(namespace.identity())),
            encoding: XmlEncoding::Utf8,
        };
        let digest = AssetDigest::from(<[u8; 32]>::from(Sha256::digest(&original)));
        Ok((
            Self {
                original,
                digest,
                kind: ParsedSource::Nsd { metadata },
            },
            namespace,
        ))
    }
    /// Catalog kind is authoritative; byte sniffing never selects another parser.
    pub fn reload(
        original: Bytes,
        metadata: &AssetSource,
        limits: Limits,
    ) -> Result<Self, EngineeringError> {
        let source = match metadata {
            AssetSource::Document {} => Self::document(original, limits)?,
            AssetSource::Scl { .. } => Self::parse_scl(original, limits)?,
            AssetSource::Mms { .. } => Self::parse_mms(original, metadata.clone(), limits)?,
            AssetSource::Nsd { .. } => {
                return Err(EngineeringError::InvalidInput(
                    "NSD originals require the namespace compiler".into(),
                ))
            }
        };
        if source.metadata() != *metadata {
            return Err(EngineeringError::Integrity(
                "source bytes and provenance differ",
            ));
        }
        Ok(source)
    }
    pub fn metadata(&self) -> AssetSource {
        match &self.kind {
            ParsedSource::Document => AssetSource::Document {},
            ParsedSource::Scl {
                encoding, profile, ..
            } => AssetSource::Scl {
                profile: match profile {
                    Profile::Edition1 => "2003",
                    Profile::Edition2 => "2007B",
                    Profile::Edition2_1 => "2007B4",
                    Profile::Edition2_2 => "2007C5",
                }
                .into(),
                encoding: *encoding,
            },
            ParsedSource::Mms { metadata } | ParsedSource::Nsd { metadata } => metadata.clone(),
        }
    }
    pub fn scl_input(&self) -> Option<(Profile, &[u8])> {
        match &self.kind {
            ParsedSource::Scl {
                canonical, profile, ..
            } => Some((*profile, canonical.as_deref().unwrap_or(&self.original))),
            ParsedSource::Mms { .. } | ParsedSource::Nsd { .. } | ParsedSource::Document => None,
        }
    }
    pub fn compile(&self, limits: Limits) -> Result<Model, EngineeringError> {
        match &self.kind {
            ParsedSource::Document => Err(EngineeringError::InvalidInput(
                "supporting document is not an engineering model".into(),
            )),
            ParsedSource::Nsd { .. } => Err(EngineeringError::InvalidInput(
                "NSD is not a server engineering model".into(),
            )),
            ParsedSource::Scl { .. } => {
                let (_, input) = self
                    .scl_input()
                    .ok_or(EngineeringError::Integrity("SCL input absent"))?;
                Document::parse(input, limits)
                    .map_err(protocol_error)?
                    .compile()
                    .map_err(protocol_error)
            }
            ParsedSource::Mms { metadata } => {
                super::observed::compile(&self.original, metadata, limits.max_model_bytes)
            }
        }
    }
}

/// Bound externally influenced error text before exposing it as a diagnostic.
pub(super) fn diagnostic(value: &str, maximum: usize) -> String {
    let mut end = value.len().min(maximum);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// Keep protocol rejection semantics at the engineering boundary, without logging input.
pub(super) fn protocol_error(error: ng_proto_iec61850::scl::error::Error) -> EngineeringError {
    EngineeringError::InvalidInput(diagnostic(&error.to_string(), 4096))
}

/// Rewrite only the validated encoding value after transcoding, never the source asset.
fn canonical_declaration(
    mut text: String,
    encoding: XmlEncoding,
    explicit_endianness: bool,
) -> Result<String, EngineeringError> {
    let mut reader = Reader::from_reader(text.as_bytes());
    let first = reader
        .read_event()
        .map_err(|_| EngineeringError::InvalidInput("invalid UTF-16 XML declaration".into()))?;
    let Event::Decl(declaration) = first else {
        if explicit_endianness {
            return Err(EngineeringError::InvalidInput(
                "UTF-16 without a BOM requires its explicit encoding declaration".into(),
            ));
        }
        return Ok(text);
    };
    let encoding_value = declaration.encoding().transpose().map_err(|_| {
        EngineeringError::InvalidInput("malformed UTF-16 encoding declaration".into())
    })?;
    let Some(value) = encoding_value else {
        if explicit_endianness {
            return Err(EngineeringError::InvalidInput(
                "UTF-16 without a BOM requires explicit UTF-16LE/BE".into(),
            ));
        }
        return Ok(text);
    };
    let expected = match encoding {
        XmlEncoding::Utf16Le => b"UTF-16LE".as_slice(),
        XmlEncoding::Utf16Be => b"UTF-16BE".as_slice(),
        XmlEncoding::Utf8 => b"UTF-8".as_slice(),
    };
    if !(value.eq_ignore_ascii_case(expected)
        || value.eq_ignore_ascii_case(b"UTF-16") && !explicit_endianness)
    {
        return Err(EngineeringError::InvalidInput(
            "XML encoding declaration contradicts its UTF-16 byte order".into(),
        ));
    }
    let declaration_end = reader.buffer_position() as usize;
    let value_pointer = value.as_ptr() as usize;
    let base_pointer = text.as_ptr() as usize;
    // The slice reader borrows declaration values. Pointer subtraction verifies
    // its span before replacement; no unsafe dereference or external span is used.
    let begin = value_pointer
        .checked_sub(base_pointer)
        .filter(|start| *start < declaration_end)
        .ok_or_else(|| {
            EngineeringError::InvalidInput("encoding value has no original declaration span".into())
        })?;
    let end = begin
        .checked_add(value.len())
        .filter(|end| *end <= declaration_end)
        .ok_or_else(|| {
            EngineeringError::InvalidInput("encoding declaration span overflow".into())
        })?;
    str::from_utf8(&value)
        .map_err(|_| EngineeringError::InvalidInput("encoding name is not ASCII".into()))?;
    drop(value);
    text.replace_range(begin..end, "UTF-8");
    Ok(text)
}
