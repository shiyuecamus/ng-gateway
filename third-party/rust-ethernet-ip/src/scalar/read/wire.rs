//! Count/request/reply admission for actual physical scalar-read messages.

use super::{shape::ReadShape, types::ReadTarget, ReadBatch};
use crate::{
    error::Result,
    request::RequestOptions,
    scalar::{invalid, msp, MAX_UNCONNECTED_REQUEST_BYTES},
};

/// One actual message and its original logical-target positions.
pub(crate) struct WireBatch {
    /// Only targets with an admitted complete value shape enter the wire batch.
    pub indices: Vec<usize>,
    /// Complete CIP request, encoded by its native owner.
    pub packet: Vec<u8>,
    /// A single bare Read Tag reply does not carry an MSP table.
    pub single: bool,
}

impl ReadBatch<'_> {
    /// Plan both directions for this work scope without copying native addresses.
    pub(crate) fn plan(
        &self,
        shapes: &[Option<ReadShape>],
        options: &RequestOptions,
        profile: crate::controller::ControllerProfile,
    ) -> Result<Vec<WireBatch>> {
        let targets = &self.targets;
        if targets.len() != shapes.len() {
            return Err(invalid("read-shape coverage differs from original targets"));
        }
        let outer = crate::cpf::UNCONNECTED_HEADER_BYTES
            + if options.mode == crate::request::MessagingMode::UnconnectedSend {
                4
            } else {
                0
            };
        let mut result = Vec::new();
        let mut indices = Vec::new();
        let mut request_bytes = msp::HEADER_BYTES;
        let mut reply_bytes = outer + msp::RESPONSE_HEADER_BYTES;
        for (index, shape) in shapes.iter().enumerate() {
            let Some(shape) = shape else {
                continue;
            };
            if profile == crate::controller::ControllerProfile::CountedScalar {
                if outer + shape.minimum_reply_bytes(options.scalar_profile)?
                    > options.max_response_bytes
                {
                    return Err(invalid(
                        "one admitted scalar reply cannot fit original response capacity",
                    ));
                }
                result.push(WireBatch::new(targets, vec![index], true)?);
                continue;
            }
            let request = targets[index].address.read_request_bytes() + msp::OFFSET_BYTES;
            let reply = shape.reply_bytes(options.scalar_profile)? + msp::OFFSET_BYTES;
            if !indices.is_empty()
                && (request_bytes + request > MAX_UNCONNECTED_REQUEST_BYTES
                    || reply_bytes + reply > options.max_response_bytes)
            {
                result.push(WireBatch::new(targets, indices, false)?);
                indices = Vec::new();
                request_bytes = msp::HEADER_BYTES;
                reply_bytes = outer + msp::RESPONSE_HEADER_BYTES;
            }
            if request_bytes + request > MAX_UNCONNECTED_REQUEST_BYTES
                || reply_bytes + reply > options.max_response_bytes
            {
                if targets[index].address.read_request_bytes() > MAX_UNCONNECTED_REQUEST_BYTES
                    || outer + shape.minimum_reply_bytes(options.scalar_profile)?
                        > options.max_response_bytes
                {
                    return Err(invalid(
                        "one admitted scalar reply cannot fit original response capacity",
                    ));
                }
                result.push(WireBatch::new(targets, vec![index], true)?);
                continue;
            }
            request_bytes += request;
            reply_bytes += reply;
            indices.push(index);
        }
        if !indices.is_empty() {
            result.push(WireBatch::new(targets, indices, false)?);
        }
        Ok(result)
    }
}

impl WireBatch {
    /// Encode exactly the original positions after count and both byte bounds pass.
    fn new(targets: &[ReadTarget<'_>], indices: Vec<usize>, single: bool) -> Result<Self> {
        let packet = if single {
            targets[indices[0]].address.read_request().to_vec()
        } else {
            msp::encode(
                indices
                    .iter()
                    .map(|&index| targets[index].address.read_request()),
                MAX_UNCONNECTED_REQUEST_BYTES,
            )?
        };
        Ok(Self {
            indices,
            packet,
            single,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        logix::{MetadataLimits, StringTemplate},
        request::{MessagingMode, RequestOptions},
        scalar::{read::types::ReadTypes, text::ScalarProfile, ScalarAddress, ScalarType},
    };
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    fn options(mode: MessagingMode, body_limit: usize) -> Result<RequestOptions> {
        RequestOptions::new(
            Instant::now() + Duration::from_secs(2),
            CancellationToken::new(),
            CancellationToken::new(),
            mode,
            body_limit,
            ScalarProfile::default(),
            MetadataLimits::default(),
        )
    }

    #[test]
    fn exact_msp_reply_budget_counts_cpf_service_headers_count_and_offsets() -> Result<()> {
        let addresses = (0..3)
            .map(|index| format!("R{index}").parse())
            .collect::<Result<Vec<ScalarAddress>>>()?;
        let types = ReadTypes::from(ScalarType::Dint);
        let targets = addresses
            .iter()
            .map(|address| ReadTarget::new(address, types))
            .collect::<Result<Vec<_>>>()?;
        let shapes = vec![Some(ReadShape::Fixed(types)); 3];
        let exact = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options(MessagingMode::DirectCip, 58)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].indices, [0, 1, 2]);
        assert!(!exact[0].single);
        let split = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options(MessagingMode::DirectCip, 57)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert_eq!(
            split
                .iter()
                .map(|batch| batch.indices.len())
                .collect::<Vec<_>>(),
            [2, 1]
        );
        Ok(())
    }

    #[test]
    fn logix_storage_padding_and_ucmm_wrapper_change_the_actual_split_boundary() -> Result<()> {
        let addresses = (0..16)
            .map(|index| format!("S{index}").parse())
            .collect::<Result<Vec<ScalarAddress>>>()?;
        let targets = addresses
            .iter()
            .map(|address| ReadTarget::new(address, ScalarType::AbbreviatedStructure.into()))
            .collect::<Result<Vec<_>>>()?;
        let shape = ReadShape::Logix(StringTemplate {
            handle: 0x1234,
            capacity: 82,
            structure_bytes: 88,
        });
        let shapes = vec![Some(shape); 16];
        let direct = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options(MessagingMode::DirectCip, 512)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        let routed = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options(MessagingMode::UnconnectedSend, 512)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert_eq!(
            direct
                .iter()
                .map(|batch| batch.indices.len())
                .collect::<Vec<_>>(),
            [5, 5, 5, 1]
        );
        assert_eq!(
            routed
                .iter()
                .map(|batch| batch.indices.len())
                .collect::<Vec<_>>(),
            [4, 4, 4, 4]
        );
        Ok(())
    }

    #[test]
    fn bare_single_read_is_admitted_when_msp_table_cannot_fit() -> Result<()> {
        let address: ScalarAddress = "R".parse()?;
        let types = ReadTypes::from(ScalarType::Dint);
        let targets = [ReadTarget::new(&address, types)?];
        let shapes = [Some(ReadShape::Fixed(types))];
        let batch = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options(MessagingMode::DirectCip, 26)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert_eq!(batch.len(), 1);
        assert!(batch[0].single);
        assert_eq!(batch[0].packet, address.read_request());
        assert!(ReadBatch::new(&targets, 0..targets.len())
            .plan(
                &shapes,
                &options(MessagingMode::DirectCip, 25)?,
                crate::controller::ControllerProfile::Logix5000
            )
            .is_err());
        Ok(())
    }

    #[test]
    fn counted_text_can_use_the_original_single_receiver_capacity_without_rejecting_a_valid_shorter_value(
    ) -> Result<()> {
        let address: ScalarAddress = "Text".parse()?;
        let targets = [ReadTarget::new(&address, ScalarType::String.into())?];
        let shapes = [Some(ReadShape::Learned(ScalarType::String))];
        let mut options = options(MessagingMode::DirectCip, 65535)?;
        options.scalar_profile =
            ScalarProfile::new(crate::scalar::text::TextEncoding::Latin1, 65535)?;
        let batch = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert_eq!(batch.len(), 1);
        assert!(batch[0].single);
        Ok(())
    }

    #[test]
    fn a_long_bare_path_does_not_require_an_unnecessary_msp_table() -> Result<()> {
        let address: ScalarAddress = format!("{}.{}", "A".repeat(254), "B".repeat(241)).parse()?;
        assert_eq!(address.read_request_bytes(), MAX_UNCONNECTED_REQUEST_BYTES);
        let target = ReadTarget::new(&address, ScalarType::Dint.into())?;
        let shape = Some(ReadShape::Fixed(ScalarType::Dint.into()));
        let batch = ReadBatch::new(&[target], 0..1).plan(
            &[shape],
            &options(MessagingMode::DirectCip, 34)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert!(batch[0].single);
        assert_eq!(batch[0].packet.len(), MAX_UNCONNECTED_REQUEST_BYTES);
        Ok(())
    }

    #[test]
    fn refused_leaf_positions_never_shift_the_remaining_original_targets() -> Result<()> {
        let addresses = (0..3)
            .map(|index| format!("R{index}").parse())
            .collect::<Result<Vec<ScalarAddress>>>()?;
        let types = ReadTypes::from(ScalarType::Dint);
        let targets = addresses
            .iter()
            .map(|address| ReadTarget::new(address, types))
            .collect::<Result<Vec<_>>>()?;
        let shapes = [
            Some(ReadShape::Fixed(types)),
            None,
            Some(ReadShape::Fixed(types)),
        ];
        let batch = ReadBatch::new(&targets, 0..targets.len()).plan(
            &shapes,
            &options(MessagingMode::DirectCip, 100)?,
            crate::controller::ControllerProfile::Logix5000,
        )?;
        assert_eq!(batch[0].indices, [0, 2]);
        Ok(())
    }
}
