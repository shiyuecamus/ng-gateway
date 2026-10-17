//! Owned native payloads retain old codec vectors and reject partial output before mutation.

use bytes::{Bytes, BytesMut};
use ng_proto_iec104::{
    asdu::{Asdu, Cause, TypeId},
    frame::{Apdu, Header},
};
use std::error::Error;

#[test]
fn decode_and_encode_asdu() -> Result<(), Box<dyn Error>> {
    let wire = Bytes::from_static(&[1, 1, 6, 0, 0x80, 0, 0, 1, 2, 3]);
    let asdu = Asdu::try_from(wire.clone())?;
    assert_eq!(asdu.identifier.type_id, TypeId::M_SP_NA_1);
    assert_eq!(asdu.identifier.variable.count(), 1);
    assert_eq!(asdu.identifier.transmission.cause, Cause::Activation);
    assert_eq!(asdu.identifier.originator, 0);
    assert_eq!(asdu.identifier.common_address, 0x80);
    assert_eq!(asdu.raw.as_ref(), [0, 1, 2, 3]);
    assert_eq!(Bytes::try_from(asdu)?, wire);
    Ok(())
}

#[test]
fn owned_native_envelope_rejects_mismatch_before_changing_output() -> Result<(), Box<dyn Error>> {
    let header = Header::try_from([0x68, 10, 0, 0, 0, 0])?;
    let mut output = BytesMut::from(&b"retained"[..]);
    let original = output.clone();
    assert!(Apdu { header, asdu: None }.encode(&mut output).is_err());
    assert_eq!(output, original);
    Ok(())
}
