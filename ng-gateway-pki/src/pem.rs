//! Strict, allocation-free PEM framing with caller-owned decode buffers.

use core::{
    error::Error as StdError,
    fmt::{Debug, Display, Formatter, Result as FmtResult},
    iter::FusedIterator,
};
use pem_rfc7468::{Decoder, Error as PemRfc7468Error};
use zeroize::Zeroize;

/// Exact supported material labels; no unrecognized block can be skipped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// A public X.509 certificate.
    Certificate,
    /// An unencrypted PKCS#8 private key.
    Pkcs8PrivateKey,
    /// A PKCS#8 encrypted private key.
    EncryptedPkcs8PrivateKey,
    /// An unencrypted PKCS#1 RSA private key.
    Pkcs1PrivateKey,
    /// An unencrypted SEC1 EC private key.
    Sec1PrivateKey,
    /// An X.509 certificate revocation list.
    RevocationList,
}

impl Kind {
    fn from_header(header: &[u8]) -> Result<Self, Error> {
        match header {
            b"-----BEGIN CERTIFICATE-----" => Ok(Self::Certificate),
            b"-----BEGIN PRIVATE KEY-----" => Ok(Self::Pkcs8PrivateKey),
            b"-----BEGIN ENCRYPTED PRIVATE KEY-----" => Ok(Self::EncryptedPkcs8PrivateKey),
            b"-----BEGIN RSA PRIVATE KEY-----" => Ok(Self::Pkcs1PrivateKey),
            b"-----BEGIN EC PRIVATE KEY-----" => Ok(Self::Sec1PrivateKey),
            b"-----BEGIN X509 CRL-----" => Ok(Self::RevocationList),
            _ if header.starts_with(b"-----BEGIN ") && header.ends_with(b"-----") => {
                Err(Error::Role)
            }
            _ => Err(Error::Framing),
        }
    }

    fn label(self) -> &'static [u8] {
        match self {
            Self::Certificate => b"CERTIFICATE",
            Self::Pkcs8PrivateKey => b"PRIVATE KEY",
            Self::EncryptedPkcs8PrivateKey => b"ENCRYPTED PRIVATE KEY",
            Self::Pkcs1PrivateKey => b"RSA PRIVATE KEY",
            Self::Sec1PrivateKey => b"EC PRIVATE KEY",
            Self::RevocationList => b"X509 CRL",
        }
    }
}

/// One file's material contract; private keys are always singular across formats.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    /// One or more public certificates.
    Certificates,
    /// Exactly one PKCS#1, PKCS#8 or SEC1 private key.
    PrivateKey,
    /// Exactly one encrypted PKCS#8 private key.
    EncryptedPrivateKey,
    /// One or more X.509 revocation lists.
    RevocationLists,
    /// One complete certificate chain followed by exactly one private key.
    Identity,
}

impl Role {
    fn accepts(self, kind: Kind) -> bool {
        matches!(
            (self, kind),
            (Self::Certificates, Kind::Certificate)
                | (
                    Self::PrivateKey,
                    Kind::Pkcs8PrivateKey | Kind::Pkcs1PrivateKey | Kind::Sec1PrivateKey
                )
                | (Self::EncryptedPrivateKey, Kind::EncryptedPkcs8PrivateKey)
                | (Self::RevocationLists, Kind::RevocationList)
                | (
                    Self::Identity,
                    Kind::Certificate
                        | Kind::Pkcs8PrivateKey
                        | Kind::Pkcs1PrivateKey
                        | Kind::Sec1PrivateKey
                )
        )
    }
}

/// A caller's complete encoded, per-block decoded, aggregate decoded and count bounds.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum complete input length, checked before scanning or decoder construction.
    pub encoded_bytes: usize,
    /// Maximum decoded length of any single block.
    pub decoded_block_bytes: usize,
    /// Maximum sum of all decoded block lengths in the complete input.
    pub decoded_total_bytes: usize,
    /// Maximum number of blocks; private-key role also enforces its singular invariant.
    pub blocks: usize,
}

/// Bounded diagnostics contain no material bytes, unknown label, or parser input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// No material was present.
    Empty,
    /// Complete input exceeded the original caller's bound.
    InputLimit,
    /// A block role was unknown or inconsistent with the file contract.
    Role,
    /// Delimiters, matching labels, or complete surrounding content were invalid.
    Framing,
    /// Complete input contained too many blocks, including mixed key formats.
    BlockLimit,
    /// A block or aggregate decoded length exceeded admission.
    DecodedLimit,
    /// Base64 syntax, padding or canonical trailing bits were invalid.
    Decode,
    /// The caller's destination did not match the admitted decoded length.
    OutputLength,
}

impl Display for Error {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str(match self {
            Self::Empty => "PEM material is empty",
            Self::InputLimit => "PEM input exceeds admission",
            Self::Role => "PEM material role is unexpected",
            Self::Framing => "PEM framing or surrounding content is invalid",
            Self::BlockLimit => "PEM block count exceeds admission",
            Self::DecodedLimit => "PEM decoded bytes exceed admission",
            Self::Decode => "PEM encoding is invalid",
            Self::OutputLength => "PEM output does not match admission",
        })
    }
}
impl StdError for Error {}

/// Complete role/count/length admission over borrowed input; DER validity is caller policy.
///
/// Construction does not decode or allocate. Base64 content is decoded only by
/// each block into a caller-owned buffer; certificates/keys/CRLs still require
/// their corresponding semantic and cryptographic validation.
pub struct Document<'a> {
    input: &'a [u8],
    count: usize,
    decoded: usize,
}

impl<'a> Document<'a> {
    /// Admit the entire document before a caller allocates any decoded objects.
    pub fn parse(input: &'a [u8], role: Role, limits: Limits) -> Result<Self, Error> {
        if input.len() > limits.encoded_bytes {
            return Err(Error::InputLimit);
        }
        let mut remaining = input;
        let mut count = 0usize;
        let mut decoded = 0usize;
        let mut identity_certificates = 0usize;
        let mut identity_keys = 0usize;
        loop {
            remaining = trim_start(remaining);
            if remaining.is_empty() {
                break;
            }
            let (block, tail) = next_block(remaining)?;
            if !role.accepts(block.kind) {
                return Err(Error::Role);
            }
            if role == Role::Identity {
                if block.kind == Kind::Certificate {
                    if identity_keys != 0 {
                        return Err(Error::Role);
                    }
                    identity_certificates = identity_certificates
                        .checked_add(1)
                        .ok_or(Error::BlockLimit)?;
                } else {
                    identity_keys = identity_keys.checked_add(1).ok_or(Error::BlockLimit)?;
                    if identity_keys != 1 {
                        return Err(Error::BlockLimit);
                    }
                }
            }
            count = count.checked_add(1).ok_or(Error::BlockLimit)?;
            if count > limits.blocks
                || (matches!(role, Role::PrivateKey | Role::EncryptedPrivateKey) && count != 1)
            {
                return Err(Error::BlockLimit);
            }
            let length = block.decoded_len();
            if length > limits.decoded_block_bytes {
                return Err(Error::DecodedLimit);
            }
            decoded = decoded
                .checked_add(length)
                .filter(|n| *n <= limits.decoded_total_bytes)
                .ok_or(Error::DecodedLimit)?;
            remaining = tail;
        }
        if count == 0 {
            return Err(Error::Empty);
        }
        if role == Role::Identity && (identity_certificates == 0 || identity_keys != 1) {
            return Err(Error::Role);
        }
        Ok(Self {
            input,
            count,
            decoded,
        })
    }

    /// Exact block count used for allocation admission and complete-file policy.
    pub const fn block_count(&self) -> usize {
        self.count
    }

    /// Exact aggregate destination length, excluding caller container overhead.
    pub const fn decoded_len(&self) -> usize {
        self.decoded
    }

    /// Iterate over all admitted material; no role or trailing content is filtered.
    pub fn blocks(&self) -> Blocks<'a> {
        Blocks {
            remaining: self.input,
            done: false,
        }
    }
}

impl Debug for Document<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output
            .debug_struct("Document")
            .field("blocks", &self.count)
            .field("decoded_bytes", &self.decoded)
            .finish_non_exhaustive()
    }
}

/// Borrowed, single-use standard decoder. Debug exposes public kind/length only.
pub struct Block<'a> {
    kind: Kind,
    decoder: Decoder<'a>,
}
impl Block<'_> {
    /// Material type admitted by the complete document.
    pub const fn kind(&self) -> Kind {
        self.kind
    }
    /// Exact required destination length; reserve its backing before allocating.
    pub fn decoded_len(&self) -> usize {
        self.decoder.remaining_len()
    }
    /// Decode into an exact caller-owned destination and erase it on any failure.
    pub fn decode_into(mut self, output: &mut [u8]) -> Result<&[u8], Error> {
        if output.len() != self.decoded_len() {
            output.zeroize();
            return Err(Error::OutputLength);
        }
        if self.decoder.decode(output).is_err() || !self.decoder.is_finished() {
            output.zeroize();
            return Err(Error::Decode);
        }
        Ok(output)
    }
}
impl Debug for Block<'_> {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output
            .debug_struct("Block")
            .field("kind", &self.kind)
            .field("decoded_bytes", &self.decoded_len())
            .finish_non_exhaustive()
    }
}

/// Fused iterator over the admitted immutable input.
pub struct Blocks<'a> {
    remaining: &'a [u8],
    done: bool,
}
impl<'a> Iterator for Blocks<'a> {
    type Item = Result<Block<'a>, Error>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let input = trim_start(self.remaining);
        if input.is_empty() {
            self.done = true;
            return None;
        }
        match next_block(input) {
            Ok((block, tail)) => {
                self.remaining = tail;
                Some(Ok(block))
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}
impl FusedIterator for Blocks<'_> {}

fn trim_start(input: &[u8]) -> &[u8] {
    let offset = input
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(input.len());
    &input[offset..]
}

fn line(input: &[u8]) -> (&[u8], &[u8]) {
    let end = input
        .iter()
        .position(|b| matches!(b, b'\r' | b'\n'))
        .unwrap_or(input.len());
    let newline = match input.get(end..) {
        Some([b'\r', b'\n', ..]) => 2,
        Some([b'\r' | b'\n', ..]) => 1,
        _ => 0,
    };
    (&input[..end], &input[end + newline..])
}

fn next_block(input: &[u8]) -> Result<(Block<'_>, &[u8]), Error> {
    let (header, mut rest) = line(input);
    let kind = Kind::from_header(header)?;
    loop {
        if rest.is_empty() {
            return Err(Error::Framing);
        }
        let (current, tail) = line(rest);
        if current.starts_with(b"-----BEGIN ") {
            return Err(Error::Framing);
        }
        if current.starts_with(b"-----END ") {
            let label = current
                .strip_prefix(b"-----END ")
                .and_then(|value| value.strip_suffix(b"-----"));
            if label != Some(kind.label()) {
                return Err(Error::Framing);
            }
            let end = input.len() - tail.len();
            // Wrapping and delimiter positions are public formatting, not key bytes.
            let decoder = Decoder::new_detect_wrap(&input[..end]).map_err(|error| match error {
                PemRfc7468Error::Base64(_) => Error::Decode,
                _ => Error::Framing,
            })?;
            if decoder.remaining_len() == 0 {
                return Err(Error::Empty);
            }
            return Ok((Block { kind, decoder }, tail));
        }
        rest = tail;
    }
}
