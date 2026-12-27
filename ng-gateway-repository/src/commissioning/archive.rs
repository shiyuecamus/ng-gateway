//! Lossless storage for immutable material. The content identity is always
//! computed over the original bytes. A shorter payload is one complete Zstd frame.
use ng_gateway_compression::{Compression, CompressionFailure, Encoded, EncodingError};
use ng_gateway_domain::error::{engineering::EngineeringError, NGError, NGResult};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use sha2::{Digest, Sha256};
use zstd::zstd_safe::{find_frame_compressed_size, get_frame_content_size, DCtx};

const DECODER_WORKSPACE: usize = 128 * 1024;

fn corrupt() -> NGError {
    EngineeringError::Integrity("invalid archived content or frame boundary").into()
}
fn capacity() -> NGError {
    EngineeringError::Capacity("commissioning archive memory").into()
}

/// The caller owns the original throughout encoding, including cancellation.
/// An incompressible record is retained verbatim, never charged as compressed.
pub(crate) fn compress(
    input: &[u8],
    budget: &ByteBudget,
    mut checkpoint: impl FnMut() -> NGResult<()>,
) -> NGResult<Option<Encoded>> {
    let encoded = Compression::Zstd
        .encode(input, budget, |_| checkpoint())
        .map_err(|failure| match failure {
            CompressionFailure::Checkpoint(cause) => cause,
            CompressionFailure::Encoding(
                EncodingError::Quota(_) | EncodingError::Allocation(_),
            ) => capacity(),
            CompressionFailure::Encoding(_) => corrupt(),
        })?;
    Ok((encoded.as_ref().len() < input.len()).then_some(encoded))
}

/// One no-dictionary, one-shot decoder per read page. Only create the native
/// context for a compressed entry. No streaming window or growing buffer is used.
pub(super) struct Decoder<'a> {
    budget: &'a ByteBudget,
    context: Option<(DCtx<'static>, ByteLease)>,
}

impl<'a> Decoder<'a> {
    pub(super) fn new(budget: &'a ByteBudget) -> Self {
        Self {
            budget,
            context: None,
        }
    }

    /// The caller has already admitted the complete output length and stored bytes.
    /// Reject concatenated frames, cross-row substitution and misleading headers.
    pub(super) fn original(
        &mut self,
        stored: Vec<u8>,
        size: usize,
        digest: [u8; 32],
    ) -> NGResult<Vec<u8>> {
        if size == 0 || stored.is_empty() || stored.len() > size {
            return Err(corrupt());
        }
        let bytes = if stored.len() == size {
            stored
        } else {
            if find_frame_compressed_size(&stored).map_err(|_| corrupt())? != stored.len()
                || get_frame_content_size(&stored).map_err(|_| corrupt())?
                    != Some(u64::try_from(size)?)
            {
                return Err(corrupt());
            }
            if self.context.is_none() {
                let credit = self
                    .budget
                    .reserve(DECODER_WORKSPACE)
                    .ok_or_else(capacity)?;
                let decoder = DCtx::try_create().ok_or_else(capacity)?;
                if decoder.sizeof() > DECODER_WORKSPACE {
                    return Err(capacity());
                }
                self.context = Some((decoder, credit));
            }
            let (decoder, _credit) = self.context.as_mut().ok_or_else(capacity)?;
            let mut output = Vec::new();
            output.try_reserve_exact(size).map_err(|_| capacity())?;
            if decoder
                .decompress(&mut output, &stored)
                .map_err(|_| corrupt())?
                != size
                || output.len() != size
                || decoder.sizeof() > DECODER_WORKSPACE
            {
                return Err(corrupt());
            }
            output
        };
        if <[u8; 32]>::from(Sha256::digest(&bytes)) != digest {
            return Err(corrupt());
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{compress, Decoder, DECODER_WORKSPACE};
    use ng_gateway_domain::error::{engineering::EngineeringError, NGError};
    use ng_gateway_runtime::admission::ByteBudget;
    use sha2::{Digest, Sha256};
    use std::error::Error;

    #[test]
    fn one_frame_roundtrips_without_growing_or_accepting_trailing_records(
    ) -> Result<(), Box<dyn Error>> {
        let data = b"{ \"scope\": 1000, \"raw\": \"\\u0030\" }".repeat(2048);
        let digest = Sha256::digest(&data).into();
        let budget = ByteBudget::try_new(8 * 1024 * 1024)?;
        {
            let encoded = compress(&data, &budget, || Ok(()))?.ok_or("no compression")?;
            let frame = encoded.as_ref();
            let mut decoder = Decoder::new(&budget);
            let held = budget.used_bytes();
            assert_eq!(decoder.original(frame.to_vec(), data.len(), digest)?, data);
            assert_eq!(budget.used_bytes(), held + DECODER_WORKSPACE);
            for (payload, n, hash) in [
                (frame.to_vec(), data.len() + 1, digest),
                (frame[..frame.len() - 1].to_vec(), data.len(), digest),
                ([frame, frame].concat(), data.len(), digest),
                (frame.to_vec(), data.len(), [44; 32]),
                (data.clone(), data.len(), [29; 32]),
            ] {
                assert!(matches!(
                    decoder.original(payload, n, hash),
                    Err(NGError::Engineering(EngineeringError::Integrity(_)))
                ));
            }
            let tiny = ByteBudget::try_new(DECODER_WORKSPACE - 1)?;
            assert!(matches!(
                Decoder::new(&tiny).original(frame.to_vec(), data.len(), digest),
                Err(NGError::Engineering(EngineeringError::Capacity(_)))
            ));
        }
        assert!(compress(&data, &budget, || Err(EngineeringError::Deadline.into())).is_err());
        assert_eq!(budget.used_bytes(), ByteBudget::control_bytes()?);
        Ok(())
    }
}
