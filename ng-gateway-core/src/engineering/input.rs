//! Strict XML encoding normalization while retaining original asset identity.

use crate::engineering::observed;
use bytes::Bytes;
use ng_engineering_iec61850::nsd_input::{self, NamespaceFacts};
use ng_gateway_domain::{
    domain::engineering::{AssetSource, XmlEncoding},
    error::engineering::EngineeringError,
};
use ng_gateway_sdk::engineering::{AssetDigest, NsdIdentity, NsdRole};
use ng_proto_iec61850::{
    engineering::Model,
    nsd,
    scl::{
        encoding::{Encoding, Error as EncodingError, NormalizedXml},
        error::Error as ErrorError,
        Document, Limits, Profile,
    },
};
use nsd::{Document as NsdDocument, Error as NsdError, Limits as NsdLimits};
use sha2::{Digest, Sha256};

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
        let normalized =
            NormalizedXml::new(&original, limits.max_input_bytes).map_err(|error| match error {
                EncodingError::Capacity(resource) => EngineeringError::Capacity(resource),
                EncodingError::Invalid(reason) => EngineeringError::InvalidInput(reason.into()),
            })?;
        let profile = Document::parse(normalized.bytes(), limits)
            .map_err(protocol_error)?
            .profile();
        let encoding = match normalized.encoding() {
            Encoding::Utf8 => XmlEncoding::Utf8,
            Encoding::Utf16Le => XmlEncoding::Utf16Le,
            Encoding::Utf16Be => XmlEncoding::Utf16Be,
        };
        let canonical = normalized.into_normalization();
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
            || !matches!(
                metadata,
                AssetSource::DraftMms { .. } | AssetSource::Mms { .. }
            )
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
        limits: NsdLimits,
        checkpoint: &mut dyn FnMut() -> Result<(), NsdError>,
    ) -> Result<(Self, NsdDocument), NsdError> {
        let kernel_role = nsd_input::role(role);
        let namespace = NsdDocument::parse(&original, kernel_role, limits, checkpoint)?;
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
            AssetSource::DraftMms { .. } | AssetSource::Mms { .. } => {
                Self::parse_mms(original, metadata.clone(), limits)?
            }
            AssetSource::Nsd { .. } => {
                return Err(EngineeringError::InvalidInput(
                    "NSD originals require the namespace compiler".into(),
                ));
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
                profile: profile.identifier().into(),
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
                observed::compile(&self.original, metadata, limits.max_model_bytes)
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
pub(super) fn protocol_error(error: ErrorError) -> EngineeringError {
    EngineeringError::InvalidInput(diagnostic(&error.to_string(), 4096))
}
