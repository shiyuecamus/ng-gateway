//! Actual native retained key publication and quota lifetime counterexamples.

use super::*;
use crate::{
    comms::{buffer::SendBuffer, chunker::Chunker},
    ResponseMessage,
};
use opcua_types::namespaces::NamespaceMap;
use opcua_types::{DataValue, ReadResponse, UAString};

/// Bind the native channel to the actual inspected domain without polling a transport.
fn channel(budget: &ByteBudget) -> SecureChannel {
    let mut channel = SecureChannel::new_no_certificate_store(Role::Client);
    channel.encoding_context = Arc::new(RwLock::new(ContextOwned::new_default(
        NamespaceMap::new(budget.clone()),
        Default::default(),
    )));
    channel.set_security_policy(SecurityPolicy::Basic256Sha256);
    channel.set_security_mode(MessageSecurityMode::SignAndEncrypt);
    // Fixture inputs are deliberately caller-owned; this test inspects the new key/cache work.
    channel
        .set_local_nonce(&[1; 32])
        .expect("Valid fixture channel nonce");
    channel.tokens = ChannelTokens::new(budget);
    channel
}

/// Zero aggregate credit cannot publish heap-backed native retained token material.
#[test]
fn native_channel_key_zero_domain_never_publishes_unadmitted_keys() {
    let root113 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root113.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    assert_eq!(
        channel.install_security_token(
            ChannelSecurityToken {
                channel_id: 1,
                token_id: 1,
                created_at: DateTime::now(),
                revised_lifetime: 10000,
            },
            &ByteString::from([2u8; 32].as_slice())
        ),
        Err(StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(
        channel
            .tokens
            .latest()
            .is_none_or(|token| token.local.is_none())
            && channel.tokens.entries.is_empty(),
        "Native key derivation published retained keys/map with zero aggregate admission"
    );
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
}

/// Valid overlapping token material stays available and charged until its actual owner retires.
#[test]
fn native_channel_key_live_token_backing_stays_charged() {
    let root114 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root114.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    for token in 1..=16 {
        channel
            .install_security_token(
                ChannelSecurityToken {
                    channel_id: 1,
                    token_id: token,
                    created_at: DateTime::now(),
                    revised_lifetime: 10000,
                },
                &ByteString::from([2u8; 32].as_slice()),
            )
            .expect("Admitted fixture keys");
        assert!(
            channel.get_remote_keys(1).is_some(),
            "Valid original token overlap was removed early"
        );
    }
    assert!(
        budget.used_bytes()
            >= channel.tokens.entries.capacity() * std::mem::size_of::<(u32, ChannelToken)>(),
        "Retained native token-key table backing escaped aggregate ownership"
    );
    drop(channel);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
}

/// A failed growth reservation cannot publish a new token, nonce, or outbound key generation.
#[test]
fn native_channel_key_failed_growth_preserves_active_generation_and_recovers(
) -> Result<(), StatusCode> {
    let root115 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root115.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    let remote = ByteString::from([2u8; 32].as_slice());
    let token = |id| ChannelSecurityToken {
        channel_id: 1,
        token_id: id,
        created_at: DateTime::now(),
        revised_lifetime: 10000,
    };
    channel.install_security_token(token(1), &remote)?;
    let capacity = channel.tokens.entries.capacity();
    for id in 2..=u32::try_from(capacity).map_err(|_| StatusCode::BadInternalError)? {
        channel.install_security_token(token(id), &remote)?;
    }
    let previous = channel.token_id();
    let mut original_ciphertext = [0u8; 16];
    channel
        .security_policy
        .symmetric_encrypt(
            channel
                .tokens
                .latest()
                .and_then(|token| token.local.as_deref())
                .ok_or(StatusCode::BadInternalError)?,
            &[0x5a; 16],
            &mut original_ciphertext,
        )
        .map_err(|error| error.status())?;
    let before = budget.used_bytes();
    let full = budget
        .reserve(budget.limit() - before)
        .ok_or(StatusCode::BadInternalError)?;
    let next = previous + 1;
    assert_eq!(
        channel.install_security_token(token(next), &ByteString::from([3u8; 32].as_slice())),
        Err(StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(channel.token_id(), previous);
    assert_eq!(channel.remote_nonce(), remote.as_ref());
    let mut unchanged_ciphertext = [0u8; 16];
    channel
        .security_policy
        .symmetric_encrypt(
            channel
                .tokens
                .latest()
                .and_then(|token| token.local.as_deref())
                .ok_or(StatusCode::BadInternalError)?,
            &[0x5a; 16],
            &mut unchanged_ciphertext,
        )
        .map_err(|error| error.status())?;
    assert_eq!(
        unchanged_ciphertext, original_ciphertext,
        "Failed new token changed outbound key bytes"
    );
    assert!(channel.get_remote_keys(1).is_some());
    assert!(channel.get_remote_keys(next).is_none());
    drop(full);
    assert_eq!(budget.used_bytes(), before);
    channel.install_security_token(token(next), &remote)?;
    assert_eq!(channel.token_id(), next);
    channel.clear_security_token();
    assert!(
        channel
            .tokens
            .latest()
            .is_none_or(|token| token.local.is_none())
            && channel.tokens.entries.is_empty()
    );
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

fn receive_pair(
    budget: &ByteBudget,
    mode: MessageSecurityMode,
) -> Result<(SecureChannel, SecureChannel), StatusCode> {
    let mut sender = channel(budget);
    let mut receiver = channel(budget);
    sender.role = Role::Server;
    receiver.role = Role::Client;
    sender.set_security_mode(mode);
    receiver.set_security_mode(mode);
    sender.set_local_nonce(&[2; 32])?;
    let token = ChannelSecurityToken {
        channel_id: 1,
        token_id: 1,
        created_at: DateTime::now(),
        revised_lifetime: 10_000,
    };
    sender.install_security_token(token.clone(), &ByteString::from([1u8; 32].as_slice()))?;
    receiver.install_security_token(token, &ByteString::from([2u8; 32].as_slice()))?;
    Ok((sender, receiver))
}

fn signed_fixture(sender: &SecureChannel, padding: u8) -> Result<Vec<u8>, StatusCode> {
    let signed_end = if sender.security_mode() == MessageSecurityMode::Sign {
        48
    } else {
        64
    };
    let size = signed_end + 32;
    let mut plain = vec![0x5a; size];
    plain[..4].copy_from_slice(b"MSGF");
    plain[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    plain[8..12].copy_from_slice(&sender.secure_channel_id().to_le_bytes());
    plain[12..16].copy_from_slice(&sender.token_id().to_le_bytes());
    plain[signed_end - 1] = padding;
    let mut wire = vec![0; size];
    assert_eq!(
        sender.seal_symmetric(
            sender
                .tokens
                .latest()
                .and_then(|token| token.local.as_deref())
                .ok_or(StatusCode::BadInternalError)?,
            &mut plain,
            0..signed_end,
            16..size,
            &mut wire
        )?,
        size
    );
    Ok(wire)
}

/// A fresh current token cannot extend the acceptance of a different expired token.
#[test]
fn native_symmetric_receive_rejects_expired_old_token_in_both_modes() -> Result<(), StatusCode> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let root116 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root116.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let (sender, mut receiver) = receive_pair(&budget, mode)?;
        let wire = signed_fixture(&sender, 0)?;
        let received = ReceivedChunk::from_bytes(wire.clone(), &budget).map_err(|e| e.status())?;
        drop(
            receiver
                .verify_received(received)
                .map(|(chunk, _)| chunk)
                .map_err(|e| e.status())?,
        );
        receiver.install_security_token(
            ChannelSecurityToken {
                channel_id: 1,
                token_id: 2,
                created_at: DateTime::now(),
                revised_lifetime: 10_000,
            },
            &ByteString::from([2u8; 32].as_slice()),
        )?;
        // Advance only the old generation's clock; the active channel remains valid.
        receiver
            .tokens
            .entries
            .get_mut(&1)
            .ok_or(StatusCode::BadInternalError)?
            .timing
            .accept_until = Instant::now() - std::time::Duration::from_millis(1);
        let received = ReceivedChunk::from_bytes(wire, &budget).map_err(|e| e.status())?;
        assert_eq!(
            receiver.verify_received(received).map(|(chunk, _)| chunk).err().map(|e| e.status()),
            Some(StatusCode::BadSecureChannelTokenUnknown),
            "An expired old token authenticated a native receive while the current token was valid: {mode:?}"
        );
    }
    Ok(())
}

/// Even an authenticated peer cannot turn an impossible padding size into an indexing panic.
#[test]
fn native_symmetric_receive_rejects_authenticated_padding_underflow() -> Result<(), StatusCode> {
    let root117 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root117.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (sender, receiver) = receive_pair(&budget, MessageSecurityMode::SignAndEncrypt)?;
    let wire = signed_fixture(&sender, 255)?;
    let received = ReceivedChunk::from_bytes(wire, &budget).map_err(|e| e.status())?;
    assert_eq!(
        receiver
            .verify_received(received)
            .map(|(chunk, _)| chunk)
            .err()
            .map(|e| e.status()),
        Some(StatusCode::BadSecurityChecksFailed)
    );
    Ok(())
}

/// A non-OPN frame must not bypass authentication when the channel mode is invalid.
#[test]
fn native_symmetric_receive_rejects_invalid_mode_before_plaintext_publication(
) -> Result<(), StatusCode> {
    let root118 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root118.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (sender, mut receiver) = receive_pair(&budget, MessageSecurityMode::SignAndEncrypt)?;
    receiver.set_security_mode(MessageSecurityMode::Invalid);
    let received =
        ReceivedChunk::from_bytes(signed_fixture(&sender, 0)?, &budget).map_err(|e| e.status())?;
    assert_eq!(
        receiver
            .verify_received(received)
            .map(|(chunk, _)| chunk)
            .err()
            .map(|e| e.status()),
        Some(StatusCode::BadSecurityModeRejected)
    );
    Ok(())
}

/// Original OpenSSL3.6.2 KDF/HMAC/CBC bytes exercise the native receive owner, not a self-roundtrip.
#[test]
fn native_symmetric_receive_matches_independent_openssl_and_recovers_quota(
) -> Result<(), StatusCode> {
    let cases: &[(MessageSecurityMode, &[u8], &[u8])] = &[
        (
            MessageSecurityMode::Sign,
            &[
                0x4d, 0x53, 0x47, 0x46, 0x50, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
                0x00, 0x00, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x00, 0x5b, 0xaa, 0x7d, 0x8c, 0x16, 0xa0, 0x8b, 0x6a,
                0xa5, 0x20, 0x22, 0xb6, 0x47, 0x33, 0x76, 0x06, 0xbd, 0x0b, 0xf9, 0x8c, 0xdb, 0x2b,
                0x43, 0x23, 0xd1, 0x83, 0x86, 0x96, 0xd5, 0x59, 0xd2, 0xdc,
            ],
            &[
                0x4d, 0x53, 0x47, 0x46, 0x50, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
                0x00, 0x00, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x00,
            ],
        ),
        (
            MessageSecurityMode::SignAndEncrypt,
            &[
                0x4d, 0x53, 0x47, 0x46, 0x60, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
                0x00, 0x00, 0x68, 0xec, 0x94, 0x21, 0x88, 0xee, 0xd2, 0x43, 0x01, 0x06, 0x09, 0x0c,
                0x70, 0x67, 0x21, 0xef, 0x5f, 0x6f, 0x31, 0x3e, 0x8f, 0xf6, 0xd7, 0x68, 0x5c, 0x8f,
                0x57, 0x93, 0xf3, 0x9b, 0x74, 0x93, 0x9e, 0xf6, 0xbd, 0xe9, 0x6e, 0xa7, 0xd3, 0xf8,
                0xd4, 0x9d, 0x6d, 0xa1, 0xd1, 0x3b, 0xe9, 0x75, 0x09, 0xbc, 0x65, 0xff, 0xea, 0x1a,
                0xf6, 0xbf, 0x60, 0x69, 0x96, 0x69, 0x6d, 0x17, 0x83, 0xb7, 0x3f, 0xa1, 0x1f, 0xcb,
                0xfa, 0xc4, 0x9c, 0xb7, 0x9f, 0x80, 0x30, 0xcc, 0x5f, 0x4f, 0xb9, 0x3d,
            ],
            &[
                0x4d, 0x53, 0x47, 0x46, 0x60, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00,
                0x00, 0x00, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
                0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a,
            ],
        ),
    ];
    for &(mode, wire, plaintext) in cases {
        let root119 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root119.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let (sender, receiver) = receive_pair(&budget, mode)?;
        drop(sender);
        let baseline = budget.used_bytes();
        let received = ReceivedChunk::from_bytes(wire.to_vec(), &budget).map_err(|e| e.status())?;
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or(StatusCode::BadInternalError)?;
        assert_eq!(
            receiver
                .verify_received(received)
                .map(|(chunk, _)| chunk)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(budget.used_bytes(), baseline + full.bytes());
        drop(full);
        assert_eq!(budget.used_bytes(), baseline);
        let received = ReceivedChunk::from_bytes(wire.to_vec(), &budget).map_err(|e| e.status())?;
        let verified = receiver
            .verify_received(received)
            .map(|(chunk, _)| chunk)
            .map_err(|e| e.status())?;
        let mut expected = plaintext.to_vec();
        expected[4..8].copy_from_slice(&(plaintext.len() as u32).to_le_bytes());
        assert_eq!(verified.chunk.data, expected);
        assert_eq!(budget.used_bytes(), baseline + wire.len());
        drop(verified);
        assert_eq!(budget.used_bytes(), baseline);
        let mut tampered = wire.to_vec();
        tampered[20] ^= 1;
        let received = ReceivedChunk::from_bytes(tampered, &budget).map_err(|e| e.status())?;
        assert_eq!(
            receiver
                .verify_received(received)
                .map(|(chunk, _)| chunk)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadSecurityChecksFailed)
        );
        assert_eq!(budget.used_bytes(), baseline);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Short authenticated layouts and non-block ciphertext fail before index arithmetic or crypto.
#[test]
fn native_symmetric_receive_rejects_short_signature_and_ciphertext() -> Result<(), StatusCode> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let root120 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root120.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let (sender, receiver) = receive_pair(&budget, mode)?;
        for size in [16usize, 20, 31, 32, 47, 48, 49, 63, 65, 95] {
            let mut wire = signed_fixture(&sender, 0)?;
            wire.resize(size, 0);
            wire[4..8].copy_from_slice(&(size as u32).to_le_bytes());
            let received = ReceivedChunk::from_bytes(wire, &budget).map_err(|e| e.status())?;
            assert_eq!(
                receiver
                    .verify_received(received)
                    .map(|(chunk, _)| chunk)
                    .err()
                    .map(|e| e.status()),
                Some(StatusCode::BadSecurityChecksFailed),
                "mode={mode:?} size={size}"
            );
        }
    }
    Ok(())
}

/// Every installed key carries one bounded monotonic deadline; another generation cannot revive it.
#[test]
fn native_channel_key_deadline_is_bounded_and_expired_install_is_atomic() -> Result<(), StatusCode>
{
    let root121 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root121.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    let wall = DateTime::now();
    let monotonic = Instant::now();
    let mut token = ChannelSecurityToken {
        channel_id: 1,
        token_id: 1,
        created_at: wall,
        revised_lifetime: 2000,
    };
    assert_eq!(
        TokenTiming::new(&token, wall, monotonic)?.accept_until,
        monotonic + std::time::Duration::from_millis(2500)
    );
    token.created_at = wall + Duration::days(1);
    assert_eq!(
        TokenTiming::new(&token, wall, monotonic)?.accept_until,
        monotonic + std::time::Duration::from_millis(2500)
    );
    token.created_at = wall - Duration::milliseconds(2500);
    assert_eq!(
        TokenTiming::new(&token, wall, monotonic).err(),
        Some(StatusCode::BadSecureChannelTokenUnknown)
    );
    token.created_at = wall;
    let remote = ByteString::from([2u8; 32].as_slice());
    channel.install_security_token(token.clone(), &remote)?;
    let before = budget.used_bytes();
    token.token_id = 2;
    token.created_at = wall - Duration::days(1);
    assert_eq!(
        channel.install_security_token(token, &remote),
        Err(StatusCode::BadSecureChannelTokenUnknown)
    );
    assert_eq!(channel.token_id(), 1);
    assert!(channel.get_remote_keys(1).is_some());
    assert!(channel.get_remote_keys(2).is_none());
    assert_eq!(budget.used_bytes(), before);
    Ok(())
}

/// Establish the Server's new outgoing token through the actual authenticated receive boundary.
fn observe_peer_token(
    server: &mut SecureChannel,
    peer: &SecureChannel,
    budget: &ByteBudget,
) -> Result<(), StatusCode> {
    let response: ResponseMessage = ReadResponse::default().into();
    let encoded = Chunker::encode(
        crate::comms::sequence_number::SequenceNumberHandle::new(
            peer.security_policy().legacy_sequence_numbers(),
        ),
        7,
        0,
        8192,
        1,
        peer,
        &response,
    )?;
    let plain = encoded.first().ok_or(StatusCode::BadInternalError)?;
    let mut bytes = vec![0; peer.encoded_chunk_size(plain, encoded.security_header())?];
    peer.apply_security(
        plain,
        encoded.security_header(),
        &mut SecurityWork::new(budget),
        &mut bytes,
    )?;
    drop(server.receive_chunk(ReceivedChunk::from_bytes(bytes, budget)?, &mut None)?);
    Ok(())
}

/// A queued old-token message must keep that token's outbound key across a real renewal.
#[tokio::test]
async fn native_outbound_epoch_queued_fragmented_message_survives_key_rotation(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut sender, mut receiver) = receive_pair(&budget, mode)?;
        let expected: ResponseMessage = ReadResponse {
            results: Some(vec![DataValue::value_only(UAString::from(
                "x".repeat(20_000),
            ))]),
            ..Default::default()
        }
        .into();
        let mut queue = SendBuffer::new(8192, 0, 0, true);
        queue.write(1, expected.clone(), &sender)?;
        sender.set_local_nonce(&[4; 32])?;
        receiver.set_local_nonce(&[3; 32])?;
        let token = ChannelSecurityToken {
            channel_id: 1,
            token_id: 2,
            created_at: DateTime::now(),
            revised_lifetime: 10_000,
        };
        sender.install_security_token(token.clone(), &ByteString::from([3u8; 32].as_slice()))?;
        receiver.install_security_token(token, &ByteString::from([4u8; 32].as_slice()))?;
        let mut plaintext = Vec::new();
        while queue.should_encode_chunks() {
            queue.encode_next_chunk(&sender)?;
            let mut wire = Vec::new();
            while queue.can_read() {
                queue.read_into_async(&mut wire, &sender).await?;
            }
            assert_eq!(u32::from_le_bytes(wire[12..16].try_into()?), 1);
            let received = ReceivedChunk::from_bytes(wire, &budget)?;
            plaintext.push(receiver.verify_received(received).map(|(chunk, _)| chunk)?);
        }
        assert!(plaintext.len() >= 3);
        let decoded = Chunker::decode::<ResponseMessage>(
            plaintext.iter().map(|value| &value.chunk),
            &receiver,
            None,
        )?;
        assert_eq!(decoded.as_ref(), &expected);
        drop(decoded);
        drop(plaintext);
        // The Server may switch only after this actual valid new-token peer message.
        observe_peer_token(&mut sender, &receiver, &budget)?;
        // Reclaimed plaintext backing must bind a fresh header to the new outbound token.
        queue.write(2, expected.clone(), &sender)?;
        let mut current_plaintext = Vec::new();
        while queue.should_encode_chunks() {
            queue.encode_next_chunk(&sender)?;
            let mut wire = Vec::new();
            while queue.can_read() {
                queue.read_into_async(&mut wire, &sender).await?;
            }
            assert_eq!(u32::from_le_bytes(wire[12..16].try_into()?), 2);
            current_plaintext.push(
                receiver
                    .verify_received(ReceivedChunk::from_bytes(wire, &budget)?)
                    .map(|(chunk, _)| chunk)?,
            );
        }
        let current = Chunker::decode::<ResponseMessage>(
            current_plaintext.iter().map(|value| &value.chunk),
            &receiver,
            None,
        )?;
        assert_eq!(current.as_ref(), &expected);
        drop(current);
        drop(current_plaintext);
        drop(queue);
        drop(sender);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Peer clock skew cannot extend the channel's enforced lifetime beyond its accepted key window.
#[test]
fn native_outbound_epoch_future_created_time_cannot_extend_channel_deadline(
) -> Result<(), StatusCode> {
    let root122 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root122.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    let token = ChannelSecurityToken {
        channel_id: 1,
        token_id: 1,
        created_at: DateTime::now() + Duration::days(1),
        revised_lifetime: 2000,
    };
    let before = Instant::now();
    channel.install_security_token(token, &ByteString::from([2u8; 32].as_slice()))?;
    let deadline = channel.token_renewal_deadline();
    assert!(
        deadline <= Instant::now() + std::time::Duration::from_millis(2500),
        "Current channel deadline escaped its negotiated lifetime: {:?}",
        deadline.duration_since(before)
    );
    Ok(())
}

/// Clearing the channel cannot return key credit while a prepared message still owns it.
#[test]
fn native_outbound_epoch_key_credit_follows_last_prepared_observer() -> Result<(), StatusCode> {
    let root123 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root123.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (mut sender, receiver) = receive_pair(&budget, MessageSecurityMode::SignAndEncrypt)?;
    let header = sender
        .make_security_header(
            super::super::message_chunk::MessageChunkType::Message,
            &budget,
        )
        .map_err(|e| e.status())?;
    let before = budget.used_bytes();
    sender
        .tokens
        .entries
        .get_mut(&1)
        .ok_or(StatusCode::BadInternalError)?
        .local = None;
    assert_eq!(budget.used_bytes(), before);
    sender.clear_security_token();
    drop(sender);
    drop(receiver);
    let retained = budget.used_bytes();
    assert!(
        retained > ByteBudget::control_bytes().expect("root layout"),
        "Prepared key owner returned its original shared allocation credit too early"
    );
    let last = header.outbound_key.clone();
    drop(header);
    assert_eq!(budget.used_bytes(), retained);
    drop(last);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// A freshly admitted key owner must retire if the following table growth cannot be admitted.
#[test]
fn native_outbound_epoch_map_growth_failure_retires_prepared_new_key() -> Result<(), StatusCode> {
    let root124 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root124.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    let remote = ByteString::from([2u8; 32].as_slice());
    let token = |id| ChannelSecurityToken {
        channel_id: 1,
        token_id: id,
        created_at: DateTime::now(),
        revised_lifetime: 10_000,
    };
    channel.install_security_token(token(1), &remote)?;
    let capacity = u32::try_from(channel.tokens.entries.capacity())
        .map_err(|_| StatusCode::BadInternalError)?;
    for id in 2..=capacity {
        channel.install_security_token(token(id), &remote)?;
    }
    let before = budget.used_bytes();
    let keys = channel
        .security_policy
        .make_secure_channel_keys(&[3; 32], &[4; 32])
        .map_err(|e| e.status())?;
    let probe = ChannelKeys::new(keys, &budget)?;
    let cost = budget.used_bytes() - before;
    drop(probe);
    assert_eq!(budget.used_bytes(), before);
    // Both directions must be admitted before this test reaches the table growth denial.
    let owner_peak = cost.checked_mul(2).ok_or(StatusCode::BadInternalError)?;
    assert_eq!(
        channel.tokens.entries.len(),
        channel.tokens.entries.capacity()
    );
    let full = budget
        .reserve(budget.limit() - before - owner_peak)
        .ok_or(StatusCode::BadInternalError)?;
    assert_eq!(
        channel
            .install_security_token(token(capacity + 1), &ByteString::from([5u8; 32].as_slice())),
        Err(StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(channel.token_id(), capacity);
    assert_eq!(channel.remote_nonce(), remote.as_ref());
    assert!(!channel.tokens.entries.contains_key(&(capacity + 1)));
    assert_eq!(budget.used_bytes(), before + full.bytes());
    drop(full);
    channel.install_security_token(token(capacity + 1), &remote)?;
    Ok(())
}

/// Expired or differently scoped prepared messages fail before deferred encoding can publish wire bytes.
#[test]
fn native_outbound_epoch_expired_and_wrong_scope_preparation_are_rejected() -> Result<(), StatusCode>
{
    let root125 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root125.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (mut sender, receiver) = receive_pair(&budget, MessageSecurityMode::SignAndEncrypt)?;
    let response: ResponseMessage = ReadResponse::default().into();
    let chunks = Chunker::encode(
        crate::comms::sequence_number::SequenceNumberHandle::new(true),
        1,
        0,
        8192,
        0,
        &sender,
        &response,
    )
    .map_err(|e| e.status())?;
    let chunk = chunks.first().ok_or(StatusCode::BadInternalError)?;
    let mut header = sender
        .make_security_header(
            crate::comms::message_chunk::MessageChunkType::Message,
            &budget,
        )
        .map_err(|e| e.status())?;
    let size = sender.encoded_chunk_size(chunk, &header)?;
    let mut wire = vec![0x5a; size];
    let original = header.expires_at;
    header.expires_at = Some(Instant::now() - std::time::Duration::from_millis(1));
    assert_eq!(
        sender.apply_security(
            chunk,
            &header,
            &mut crate::comms::secure_channel::SecurityWork::new(
                sender.context().allocation_budget()
            ),
            &mut wire
        ),
        Err(StatusCode::BadSecureChannelTokenUnknown)
    );
    assert!(wire.iter().all(|byte| *byte == 0x5a));
    header.expires_at = original;
    header.channel_id += 1;
    assert_eq!(
        sender.apply_security(
            chunk,
            &header,
            &mut crate::comms::secure_channel::SecurityWork::new(
                sender.context().allocation_budget()
            ),
            &mut wire
        ),
        Err(StatusCode::BadInvalidState)
    );
    assert!(wire.iter().all(|byte| *byte == 0x5a));
    sender
        .tokens
        .entries
        .get_mut(&1)
        .map(|token| &mut token.timing)
        .ok_or(StatusCode::BadInternalError)?
        .send_until = Instant::now() - std::time::Duration::from_millis(1);
    assert_eq!(
        sender
            .make_security_header(
                crate::comms::message_chunk::MessageChunkType::Message,
                &budget
            )
            .err()
            .map(|e| e.status()),
        Some(StatusCode::BadSecureChannelTokenUnknown)
    );
    drop(receiver);
    Ok(())
}

/// Equal wire IDs and an aggregate quota do not authorize another local association to send a queue.
#[test]
fn native_channel_incarnation_foreign_peer_with_same_wire_ids_is_rejected() -> Result<(), StatusCode>
{
    let root126 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root126.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (sender, receiver) = receive_pair(&budget, MessageSecurityMode::SignAndEncrypt)?;
    let mut foreign = channel(&budget);
    foreign.install_security_token(
        ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: DateTime::now(),
            revised_lifetime: 10_000,
        },
        &ByteString::from([9u8; 32].as_slice()),
    )?;
    assert_eq!(foreign.secure_channel_id(), sender.secure_channel_id());
    assert_eq!(foreign.token_id(), sender.token_id());
    let mut queue = SendBuffer::new(8192, 0, 0, true);
    let response: ResponseMessage = ReadResponse::default().into();
    queue.write(1, response, &sender).map_err(|e| e.status())?;
    assert_eq!(queue.encode_next_chunk(&foreign),Err(StatusCode::BadInvalidState), "A different native association encoded a retained queue using only matching wire IDs/profile/quota");
    assert!(!queue.can_read());
    assert!(queue.should_encode_chunks());
    queue.encode_next_chunk(&sender)?;
    assert!(queue.can_read());
    drop(queue);
    drop(foreign);
    drop(sender);
    drop(receiver);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Reconnect invalidates prepared messages even when the remote server reuses its wire identifiers.
#[test]
fn native_channel_incarnation_reconnect_same_wire_ids_rejects_old_queue() -> Result<(), StatusCode>
{
    let root127 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root127.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let (mut sender, receiver) = receive_pair(&budget, MessageSecurityMode::SignAndEncrypt)?;
    let mut queue = SendBuffer::new(8192, 0, 0, true);
    let response: ResponseMessage = ReadResponse::default().into();
    queue.write(1, response, &sender).map_err(|e| e.status())?;
    sender.clear_security_token();
    sender.set_local_nonce(&[4; 32])?;
    sender.install_security_token(
        ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: DateTime::now(),
            revised_lifetime: 10_000,
        },
        &ByteString::from([5u8; 32].as_slice()),
    )?;
    assert_eq!(
        queue.encode_next_chunk(&sender),
        Err(StatusCode::BadInvalidState),
        "Reconnect revived a queue from the retired local association"
    );
    assert!(!queue.can_read());
    drop(queue);
    drop(sender);
    drop(receiver);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Identity exhaustion reaches the real IO admission boundary before queue or crypto allocation.
#[test]
fn native_channel_incarnation_unavailable_refuses_before_retaining_outbound_work() {
    let root128 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root128.checked_add(0).expect("test quota total"))
        .expect("test budget admission");
    let channel = channel(&budget);
    channel
        .incarnation
        .set(Err(StatusCode::BadResourceUnavailable))
        .expect("Unbound fixture identity");
    let mut queue = SendBuffer::new(8192, 0, 0, true);
    let response: ResponseMessage = ReadResponse::default().into();
    assert_eq!(
        queue.write(1, response, &channel).err().map(|e| e.status()),
        Some(StatusCode::BadResourceUnavailable)
    );
    assert_eq!(
        channel
            .make_security_header(
                crate::comms::message_chunk::MessageChunkType::Message,
                &budget
            )
            .err()
            .map(|e| e.status()),
        Some(StatusCode::BadResourceUnavailable)
    );
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    assert!(!queue.can_read() && !queue.should_encode_chunks());
}

#[test]
fn native_remote_key_storage_survives_token_table_growth() -> Result<(), StatusCode> {
    let root129 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(
        root129
            .checked_add(4 * 1024 * 1024)
            .expect("test quota total"),
    )
    .expect("test budget admission");
    let mut channel = channel(&budget);
    let remote = ByteString::from([2_u8; 32].as_slice());
    let token = |id| ChannelSecurityToken {
        channel_id: 1,
        token_id: id,
        created_at: DateTime::now(),
        revised_lifetime: 10_000,
    };
    channel.install_security_token(token(1), &remote)?;
    let published = std::ptr::from_ref(
        channel
            .get_remote_keys(1)
            .ok_or(StatusCode::BadInternalError)?,
    );
    let initial = channel.tokens.entries.capacity();
    let count = u32::try_from(initial + 1).map_err(|_| StatusCode::BadInternalError)?;
    for id in 2..=count {
        channel.install_security_token(token(id), &remote)?;
    }
    assert!(channel.tokens.entries.capacity() > initial);
    assert_eq!(
        std::ptr::from_ref(
            channel
                .get_remote_keys(1)
                .ok_or(StatusCode::BadInternalError)?
        ),
        published,
        "remote token table growth must not move published inline key backing"
    );
    drop(channel);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn native_token_table_reserved_data_slots_refuse_growth_and_recover() -> Result<(), StatusCode> {
    let root = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root.checked_add(4 * 1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut channel = channel(&budget);
    channel.tokens.reserve(112)?;
    let held = budget.used_bytes();
    let occupied = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(StatusCode::BadInternalError)?;
    channel.tokens.reserve(112)?;
    assert_eq!(
        channel.tokens.reserve(113),
        Err(StatusCode::BadEncodingLimitsExceeded)
    );
    assert!(channel.tokens.entries.is_empty());
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(occupied);
    assert_eq!(budget.used_bytes(), held);
    channel.tokens.reserve(113)?;
    assert!(budget.used_bytes() > held);
    drop(channel);
    assert_eq!(budget.used_bytes(), root);
    Ok(())
}

/// Actual secure transport reuse cannot require a new padding/signature workspace each frame.
#[tokio::test]
async fn native_secure_warm_transmit_reuses_original_scratch_at_full_quota(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let (sender, receiver) = receive_pair(&budget, mode)?;
        let channel_bytes = budget.used_bytes();
        let expected: ResponseMessage = ReadResponse {
            results: Some(vec![DataValue::value_only(42u32)]),
            ..Default::default()
        }
        .into();
        let mut queue = SendBuffer::new(8192, 0, 0, true);
        queue.write(1, expected.clone(), &sender)?;
        while queue.should_encode_chunks() || queue.can_read() {
            if queue.should_encode_chunks() {
                queue.encode_next_chunk(&sender)?;
            }
            queue
                .read_into_async(&mut tokio::io::sink(), &sender)
                .await?;
        }
        let retained = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - retained)
            .ok_or("occupy only unused original secure domain quota")?;
        for id in 2..=4 {
            queue.write(id, expected.clone(), &sender)?;
            queue
                .encode_next_chunk(&sender)
                .expect("equal warm secure work must reuse original padding/signature backing");
            while queue.can_read() {
                queue
                    .read_into_async(&mut tokio::io::sink(), &sender)
                    .await?;
            }
            assert_eq!(budget.used_bytes(), budget.limit());
        }
        drop(pressure);
        drop(sender);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            retained - channel_bytes + ByteBudget::control_bytes().expect("root layout"),
            "idle backing must not retain prepared headers or old channel keys"
        );
        drop(queue);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Cipher staging admits the full replacement peak and never releases live original backing.
#[test]
fn native_security_workspace_growth_requires_old_plus_new_capacity() -> Result<(), StatusCode> {
    let root131 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root131.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let mut work = SecurityWork::new(&budget);
    work.reserve(128)?;
    work.data.resize(128, 0x5a);
    work.clear();
    let original = work.data.as_ptr();
    let retained = budget.used_bytes();
    let pressure = budget
        .reserve(budget.limit() - retained - 255)
        .ok_or(StatusCode::BadInternalError)?;
    assert_eq!(
        work.reserve(256),
        Err(StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(work.data.as_ptr(), original);
    assert_eq!(
        work.lease.bytes(),
        retained - ByteBudget::control_bytes().expect("root layout")
    );
    work.reserve(128)?;
    work.data.resize(128, 0);
    assert!(work.data.iter().all(|byte| *byte == 0));
    work.clear();
    drop(pressure);
    work.reserve(256)?;
    assert_eq!(
        budget.used_bytes(),
        work.data.capacity() + ByteBudget::control_bytes().expect("root layout")
    );
    drop(work);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Real crypto clears retained plaintext on success/error and refuses a foreign scratch domain.
#[test]
fn native_security_workspace_zeroizes_real_crypto_and_rejects_foreign_before_io(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let root132 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root132.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let (sender, receiver) = receive_pair(&budget, mode)?;
        let response: ResponseMessage = ReadResponse::default().into();
        let chunks = Chunker::encode(
            crate::comms::sequence_number::SequenceNumberHandle::new(true),
            1,
            0,
            8192,
            0,
            &sender,
            &response,
        )?;
        let chunk = chunks.first().ok_or("actual plaintext chunk")?;
        let mut header = sender.make_security_header(
            crate::comms::message_chunk::MessageChunkType::Message,
            &budget,
        )?;
        let size = sender.encoded_chunk_size(chunk, &header)?;
        let mut wire = vec![0; size];
        let mut work = SecurityWork::new(&budget);
        assert_eq!(
            sender.apply_security(chunk, &header, &mut work, &mut wire)?,
            size
        );
        let pointer = work.data.as_ptr();
        let capacity = work.data.capacity();
        assert!(capacity > 0 && work.data.is_empty());
        work.data.resize(capacity, 0);
        assert!(work.data.iter().all(|byte| *byte == 0));
        work.clear();
        let root133 = ByteBudget::control_bytes().expect("test root layout");
        let foreign_budget =
            ByteBudget::try_new(root133.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let mut foreign = SecurityWork::new(&foreign_budget);
        wire.fill(0x6b);
        assert_eq!(
            sender.apply_security(chunk, &header, &mut foreign, &mut wire),
            Err(StatusCode::BadInvalidState)
        );
        assert!(wire.iter().all(|byte| *byte == 0x6b));
        assert_eq!(
            foreign_budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let retained = budget.used_bytes();
        let pressure = budget
            .reserve(budget.limit() - retained)
            .ok_or("only unused original credit")?;
        assert_eq!(
            sender.apply_security(chunk, &header, &mut work, &mut wire)?,
            size
        );
        assert_eq!(work.data.as_ptr(), pointer);
        assert_eq!(work.data.capacity(), capacity);
        assert!(work.data.is_empty());
        assert_eq!(budget.used_bytes(), budget.limit());
        header.expires_at = Some(Instant::now() - std::time::Duration::from_millis(1));
        wire.fill(0x6b);
        assert_eq!(
            sender.apply_security(chunk, &header, &mut work, &mut wire),
            Err(StatusCode::BadSecureChannelTokenUnknown)
        );
        assert!(wire.iter().all(|byte| *byte == 0x6b));
        assert!(work.data.is_empty());
        assert_eq!(work.data.as_ptr(), pointer);
        drop(pressure);
        drop(foreign);
        drop(work);
        drop(header);
        drop(chunks);
        drop(sender);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// A frame encoded while valid cannot enter the real writer after its original send-token deadline.
#[tokio::test]
async fn native_actual_writer_refuses_already_encoded_frame_after_original_token_expiry(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in [
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let (mut sender, mut receiver) = receive_pair(&budget, mode)?;
        sender.set_local_nonce(&[4; 32])?;
        receiver.set_local_nonce(&[3; 32])?;
        let token = ChannelSecurityToken {
            channel_id: 1,
            token_id: 2,
            created_at: DateTime::now(),
            revised_lifetime: 80,
        };
        sender.install_security_token(token.clone(), &ByteString::from([3u8; 32].as_slice()))?;
        receiver.install_security_token(token, &ByteString::from([4u8; 32].as_slice()))?;
        observe_peer_token(&mut sender, &receiver, &budget)?;
        let response: ResponseMessage = ReadResponse::default().into();
        let mut queue = SendBuffer::new(8192, 0, 0, true);
        queue.write(1, response, &sender)?;
        queue.encode_next_chunk(&sender)?;
        tokio::time::sleep(std::time::Duration::from_millis(110)).await;
        let mut actual_wire = Vec::new();
        let rejected = queue
            .read_into_async(&mut actual_wire, &sender)
            .await
            .is_err();
        let emitted = actual_wire.len();
        drop(queue);
        drop(sender);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert!(
            rejected,
            "real writer accepted an expired original-token frame after encoding"
        );
        assert_eq!(
            emitted, 0,
            "expired original frame must not publish any new wire bytes"
        );
    }
    Ok(())
}

/// The original token timer must wake a blocked real writer without any new I/O readiness.
#[tokio::test]
async fn native_pending_partial_writer_expires_original_token_in_none_sign_and_encrypt(
) -> Result<(), Box<dyn std::error::Error>> {
    for mode in [
        MessageSecurityMode::None,
        MessageSecurityMode::Sign,
        MessageSecurityMode::SignAndEncrypt,
    ] {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut sender = channel(&budget);
        sender.set_security_mode(mode);
        if mode == MessageSecurityMode::None {
            sender.set_security_policy(SecurityPolicy::None);
            sender.set_local_nonce(&[])?;
        } else {
            sender.set_local_nonce(&[4; 32])?;
        }
        let remote = if mode == MessageSecurityMode::None {
            ByteString::null()
        } else {
            ByteString::from([3u8; 32].as_slice())
        };
        sender.install_security_token(
            ChannelSecurityToken {
                channel_id: 1,
                token_id: 2,
                created_at: DateTime::now(),
                revised_lifetime: 150,
            },
            &remote,
        )?;
        let mut queue = SendBuffer::new(8192, 0, 0, true);
        queue.write(1, ResponseMessage::from(ReadResponse::default()), &sender)?;
        queue.encode_next_chunk(&sender)?;
        let (mut writer, mut reader) = tokio::io::duplex(1);
        queue.read_into_async(&mut writer, &sender).await?;
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            queue.read_into_async(&mut writer, &sender),
        )
        .await?
        .expect_err("original token expiry must wake the already-blocked writer");
        assert_eq!(error.status(), StatusCode::BadSecureChannelTokenUnknown);
        assert!(
            queue.can_read(),
            "partly sent frame remains owned until its association closes"
        );
        let mut byte = [0];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut byte).await?;
        assert_eq!(byte[0], b'M');
        drop(error);
        drop(queue);
        drop(sender);
        drop(writer);
        drop(reader);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Revocation linearizes before the next poll and no channel read guard survives a Pending writer.
#[tokio::test]
async fn native_pending_writer_rechecks_original_incarnation_before_next_real_poll(
) -> Result<(), Box<dyn std::error::Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let mut channel = channel(&budget);
    channel.install_security_token(
        ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: DateTime::now(),
            revised_lifetime: 10000,
        },
        &ByteString::from([2u8; 32].as_slice()),
    )?;
    let sender = Arc::new(RwLock::new(channel));
    let mut queue = SendBuffer::new(8192, 0, 0, true);
    {
        let channel = sender.read();
        queue.write(1, ResponseMessage::from(ReadResponse::default()), &channel)?;
        queue.encode_next_chunk(&channel)?;
    }
    let (mut writer, mut reader) = tokio::io::duplex(1);
    queue.read_into_async(&mut writer, sender.as_ref()).await?;
    {
        let pending = queue.read_into_async(&mut writer, sender.as_ref());
        tokio::pin!(pending);
        std::future::poll_fn(|context| {
            assert!(std::future::Future::poll(pending.as_mut(), context).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        {
            let mut channel = sender
                .try_write()
                .ok_or("writer kept channel read lock across Pending/await")?;
            channel.set_security_mode(MessageSecurityMode::Sign);
        }
        let mut byte = [0];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut byte).await?;
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
            .await?
            .expect_err("revoked association must fail before another actual poll_write");
        assert_eq!(error.status(), StatusCode::BadInvalidState);
    }
    assert!(queue.can_read());
    drop(queue);
    drop(sender);
    drop(writer);
    drop(reader);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
