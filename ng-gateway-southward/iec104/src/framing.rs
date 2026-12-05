use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use bytes::BytesMut;
use ng_proto_iec104::{
    asdu::{Asdu, Identifier, IDENTIFIER_BYTES},
    frame::{Apdu, Frame, Kind, HEADER_BYTES},
};
use tokio_util::codec::{Decoder, Encoder};

#[derive(Debug, PartialEq, Default)]
pub struct Codec;

impl Encoder<Apdu> for Codec {
    type Error = AnyhowError;

    fn encode(&mut self, apdu: Apdu, buf: &mut BytesMut) -> AnyhowResult<()> {
        apdu.encode(buf)?;

        Ok(())
    }
}

impl Decoder for Codec {
    type Item = Apdu;

    type Error = AnyhowError;

    fn decode(&mut self, buf: &mut BytesMut) -> AnyhowResult<Option<Self::Item>> {
        let Some(frame) = Frame::parse(buf.as_ref())? else {
            return Ok(None);
        };
        let header = frame.header();
        let len = header.wire_len();
        // Validate through borrowed bytes, then move one frame without copying the pending stream.
        let identifier = if matches!(header.kind(), Kind::Information { .. }) {
            let identifier = Identifier::try_from(&frame.payload()[..IDENTIFIER_BYTES])?;
            identifier.validate_payload(&frame.payload()[IDENTIFIER_BYTES..])?;
            Some(identifier)
        } else {
            None
        };
        let consumed = buf.split_to(len).freeze();
        let asdu = identifier.map(|identifier| Asdu {
            identifier,
            raw: consumed.slice(HEADER_BYTES + IDENTIFIER_BYTES..),
        });
        Ok(Some(Apdu { header, asdu }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result as AnyhowResult;
    use bytes::Bytes;
    use ng_proto_iec104::{
        asdu::{Transmission, TypeId, VariableStructure},
        frame::{Function, Header, Sequence, MAX_FRAME_BYTES},
    };

    /// Invalid framing/ASDU identifier cannot yield success or consume a following message.
    #[test]
    fn invalid_frame_or_asdu_identifier_never_consumes_or_returns_success() -> AnyhowResult<()> {
        for invalid in [
            vec![0x68, 4, 0, 0, 0, 0],
            vec![0x68, 10, 0, 0, 1, 0, 1, 1, 3, 0, 1, 0],
            vec![0x68, 10, 0, 0, 0, 0, 255, 1, 3, 0, 1, 0],
            vec![0x68, 10, 0, 0, 0, 0, 1, 1, 255, 0, 1, 0],
            vec![0x68, 4, 15, 0, 0, 0],
        ] {
            let mut input = BytesMut::from(invalid.as_slice());
            input.extend_from_slice(&[0x68, 4, 7, 0, 0, 0]);
            let original = input.clone();
            assert!(Codec.decode(&mut input).is_err());
            assert_eq!(input, original);
        }
        for reserved in 52..=57 {
            let mut input =
                BytesMut::from(&[0x68, 14, 0, 0, 0, 0, reserved, 1, 3, 0, 1, 0, 1, 0, 0, 1][..]);
            input.extend_from_slice(&[0x68, 4, 7, 0, 0, 0]);
            let original = input.clone();
            assert!(Codec.decode(&mut input).is_err());
            assert_eq!(
                input, original,
                "reserved ASDU identity cannot consume a following frame"
            );
        }
        let mut input = BytesMut::from(&[0x68, 14, 0, 0, 0, 0, 1, 1, 3, 0, 1, 0, 1, 0, 0, 1][..]);
        input.extend_from_slice(&[0x68, 4, 7, 0, 0, 0]);
        let first = Codec
            .decode(&mut input)?
            .ok_or_else(|| anyhow::anyhow!("I-frame absent"))?;
        assert!(first.asdu.is_some());
        assert_eq!(input.as_ref(), &[0x68, 4, 7, 0, 0, 0]);
        assert!(Codec
            .decode(&mut input)?
            .ok_or_else(|| anyhow::anyhow!("U-frame absent"))?
            .asdu
            .is_none());
        Ok(())
    }

    /// An invalid outgoing header/body pair is rejected before any bytes reach the writer.
    #[test]
    fn encoding_rejects_header_payload_mismatch_without_partial_output() -> AnyhowResult<()> {
        let header = Header::try_from([0x68, 10, 0, 0, 0, 0])?;
        let mut output = BytesMut::from(&b"retained"[..]);
        let original = output.clone();
        assert!(Codec
            .encode(Apdu { header, asdu: None }, &mut output)
            .is_err());
        assert_eq!(output, original);
        Ok(())
    }

    #[test]
    fn decode_iapci() -> AnyhowResult<()> {
        let mut codec = Codec;
        let mut buf = BytesMut::from(
            &[
                0x68, 0x0e, 0x02, 0x00, 0x02, 0x00, 1, 1, 3, 0, 1, 0, 1, 0, 0, 1,
            ][..],
        );
        let apdu = codec
            .decode(&mut buf)?
            .ok_or_else(|| anyhow::anyhow!("complete I-frame missing"))?;
        let apci_kind = apdu.header.kind();
        match apci_kind {
            Kind::Information { send, receive } => {
                assert_eq!(u16::from(send), 0x01);
                assert_eq!(u16::from(receive), 0x01);
            }
            _ => panic!(),
        }
        assert!(buf.is_empty());
        Ok(())
    }

    #[test]
    fn decode_sapci() {
        let mut codec = Codec;
        let mut buf = BytesMut::from(&[0x68, 0x04, 0x01, 0x00, 0x02, 0x00][..]);
        let apdu = codec.decode(&mut buf).unwrap().unwrap();
        let apci_kind = apdu.header.kind();
        match apci_kind {
            Kind::Supervisory { receive } => {
                assert_eq!(u16::from(receive), 0x01);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn decode_uapci() {
        let mut codec = Codec;
        let mut buf = BytesMut::from(&[0x68, 0x04, 0x07, 0x00, 0x00, 0x00][..]);
        let apdu = codec.decode(&mut buf).unwrap().unwrap();
        let apci_kind = apdu.header.kind();
        match apci_kind {
            Kind::Unnumbered(function) => {
                assert_eq!(function, Function::StartActivation);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn encode_iapci() -> AnyhowResult<()> {
        let mut codec = Codec;
        let apdu = Apdu {
            header: Header::try_from((
                Kind::Information {
                    send: Sequence::try_from(1)?,
                    receive: Sequence::try_from(1)?,
                },
                IDENTIFIER_BYTES + 8,
            ))?,
            asdu: Some(Asdu {
                identifier: Identifier {
                    type_id: TypeId::M_SP_NA_1,
                    variable: VariableStructure::from(0x02),
                    transmission: Transmission::try_from(0x06).unwrap(),
                    originator: 0,
                    common_address: 0,
                },
                raw: Bytes::from_static(&[0x01, 0x00, 0x00, 0x11, 0x02, 0x00, 0x00, 0x10]),
            }),
        };
        let want = [
            0x68,
            0x04 + IDENTIFIER_BYTES as u8 + 8,
            0x02,
            0x00,
            0x02,
            0x00,
            0x01,
            0x02,
            0x06,
            0x00,
            0x00,
            0x00,
            0x01,
            0x00,
            0x00,
            0x11,
            0x02,
            0x00,
            0x00,
            0x10,
        ];

        let mut buf = BytesMut::with_capacity(MAX_FRAME_BYTES);
        codec.encode(apdu, &mut buf).unwrap();
        assert_eq!(buf.as_ref(), &want[..]);
        Ok(())
    }
}
