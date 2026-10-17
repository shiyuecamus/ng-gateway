//! Independent byte-level admission regressions before kernel extraction.

use super::{handshake, ConnectionConfig};
use crate::framing::Codec;
use crate::types::CpuType;
use ng_proto_s7::{
    address::Address,
    reassembly::Assembly,
    transport::{Packet, Tpdu},
};
use std::{error::Error, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::codec::Framed;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

// RFC1006 class0 CC fixture with explicit destination/source references and 1024-byte TPDU.
const WRONG_CC_REFERENCE: &[u8] = &[
    3, 0, 0, 22, 17, 0xd0, 0, 2, 0, 1, 0, 0xc1, 2, 1, 0, 0xc2, 2, 1, 0, 0xc0, 1, 10,
];
// S7 AckData of SetupCommunication with reference1, eight parameter bytes and no data.
const WRONG_SETUP_REFERENCE: &[u8] = &[
    3, 0, 0, 27, 2, 0xf0, 0x80, 0x32, 3, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0, 0xf0, 0, 0, 8, 0, 80, 3,
    0xc0,
];

async fn complete_request(peer: &mut tokio::io::DuplexStream) -> TestResult {
    let mut header = [0; 4];
    peer.read_exact(&mut header).await?;
    assert_eq!(&header[..2], &[3, 0]);
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if !(7..=1024).contains(&length) {
        return Err("fixture request length out of bounds".into());
    }
    let mut payload = vec![0; length - 4];
    peer.read_exact(&mut payload).await?;
    Ok(())
}

#[test]
fn complete_eot_with_truncated_ack_header_cannot_become_a_fragment() {
    let wire = &[3, 0, 0, 17, 2, 0xf0, 0x80, 0x32, 3, 0, 0, 0, 1, 0, 0, 0, 0];
    let Tpdu::Data { end, payload } = Packet::decode(wire, 1024)
        .expect("complete transport fixture")
        .tpdu
    else {
        panic!("DT fixture");
    };
    let mut assembly =
        Assembly::new(960, 16, Duration::from_secs(1)).expect("qualified assembly budget");
    assert!(
        assembly
            .receive(payload, end, std::time::Instant::now())
            .is_err(),
        "complete EOT malformed AckData was accepted as a waiting fragment"
    );
}

#[tokio::test]
async fn cc_cannot_accept_a_different_connection_reference() -> TestResult {
    let config = Arc::new(ConnectionConfig {
        read_timeout: Duration::from_millis(200),
        write_timeout: Duration::from_millis(200),
        ..ConnectionConfig::default()
    });
    let (stream, mut peer) = tokio::io::duplex(1024);
    let mut transport = Framed::new(stream, Codec::default());
    let (result, peer_result) = tokio::join!(
        handshake::iso_connect(
            &mut transport,
            config,
            Arc::new(arc_swap::ArcSwapOption::empty()),
            tokio_util::sync::CancellationToken::new()
        ),
        async {
            complete_request(&mut peer).await?;
            peer.write_all(WRONG_CC_REFERENCE).await?;
            Ok::<_, Box<dyn Error + Send + Sync>>(())
        }
    );
    peer_result?;
    assert!(
        result.is_err(),
        "CC from a different CR reference established this connection"
    );
    Ok(())
}

#[tokio::test]
async fn setup_cannot_accept_a_different_request_reference() -> TestResult {
    let config = Arc::new(ConnectionConfig {
        read_timeout: Duration::from_millis(200),
        write_timeout: Duration::from_millis(200),
        ..ConnectionConfig::default()
    });
    let (stream, mut peer) = tokio::io::duplex(1024);
    let mut transport = Framed::new(stream, Codec::default());
    let (result, peer_result) = tokio::join!(
        handshake::negotiation(
            &mut transport,
            config,
            0x1234,
            1024,
            Arc::new(arc_swap::ArcSwapOption::empty()),
            tokio_util::sync::CancellationToken::new()
        ),
        async {
            complete_request(&mut peer).await?;
            peer.write_all(WRONG_SETUP_REFERENCE).await?;
            Ok::<_, Box<dyn Error + Send + Sync>>(())
        }
    );
    peer_result?;
    assert!(
        result.is_err(),
        "Setup response inherited another job's reference"
    );
    Ok(())
}

#[test]
fn tsap_rack_slot_fields_cannot_alias_or_reject_valid_five_bit_slots() -> TestResult {
    for rack in 0..=7 {
        for slot in 0..=31 {
            let target = CpuType::S7300.tsaps(rack, slot)?;
            assert_eq!(
                u16::from(target.1) & 0xff,
                u16::from(rack) * 32 + u16::from(slot)
            );
        }
    }
    assert!(
        CpuType::S7300.tsaps(8, 0).is_err(),
        "rack8 silently aliases rack0"
    );
    Ok(())
}

#[test]
fn longer_datetime_address_token_has_one_precise_owner() -> TestResult {
    let address = "DB1.DATETIMELONG0".parse::<Address>()?;
    assert_eq!(address.db_number, 1);
    assert_eq!(address.byte_address, 0);
    Ok(())
}
