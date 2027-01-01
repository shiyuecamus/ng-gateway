//! Local defensive regressions for token validity and role-specific renewal.

use super::*;
use crate::{
    comms::{buffer::SendBuffer, chunker::Chunker, sequence_number::SequenceNumberHandle},
    ResponseMessage,
};
use opcua_types::ReadResponse;

/// Construct one real native owner in the inspected aggregate domain.
fn channel(role: Role, budget: &ByteBudget) -> SecureChannel {
    let mut channel = SecureChannel::new_no_certificate_store(Role::Client);
    channel.role = role;
    channel.encoding_context = Arc::new(RwLock::new(ContextOwned::new_default(
        NamespaceMap::new(budget.clone()),
        DecodingOptions::default(),
    )));
    channel.tokens = ChannelTokens::new(budget);
    channel
}

/// Give each test a long, deterministic lifetime without sleeping.
fn token(id: u32) -> ChannelSecurityToken {
    ChannelSecurityToken {
        channel_id: 1,
        token_id: id,
        created_at: DateTime::now(),
        revised_lifetime: 60_000,
    }
}

/// Encode ordinary legal native data entirely in local admitted memory.
fn wire(channel: &SecureChannel, first_sequence: u32) -> Result<Vec<u8>, StatusCode> {
    let mut sequence =
        SequenceNumberHandle::new(channel.security_policy().legacy_sequence_numbers());
    sequence.set(first_sequence);
    let message: ResponseMessage = ReadResponse::default().into();
    let encoded = Chunker::encode(sequence, 1, 0, 8192, 1, channel, &message)?;
    let plain = encoded.first().ok_or(StatusCode::BadInternalError)?;
    let size = channel.encoded_chunk_size(plain, encoded.security_header())?;
    let mut output = vec![0; size];
    let written = channel.apply_security(
        plain,
        encoded.security_header(),
        &mut SecurityWork::new(channel.context().allocation_budget()),
        &mut output,
    )?;
    output.truncate(written);
    Ok(output)
}

/// Unknown or zero identities cannot bypass None-mode receive eligibility.
#[test]
fn token_lifecycle_none_unknown_token_is_rejected_for_each_role() -> Result<(), StatusCode> {
    for role in [Role::Client, Role::Server] {
        let root134 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root134.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let mut receiver = channel(role, &budget);
        receiver.install_security_token(token(1), &ByteString::null())?;
        for invalid in [0_u32, 99] {
            let mut bytes = wire(&receiver, 1)?;
            bytes[12..16].copy_from_slice(&invalid.to_le_bytes());
            let received = ReceivedChunk::from_bytes(bytes, &budget)?;
            assert_eq!(
                receiver
                    .receive_chunk(received, &mut None)
                    .err()
                    .map(|e| e.status()),
                Some(StatusCode::BadSecureChannelTokenUnknown),
                "None still requires a currently eligible token identity"
            );
        }
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// None retains the negotiated token expiry for both real roles.
#[test]
fn token_lifecycle_none_expired_token_is_rejected_for_each_role() -> Result<(), StatusCode> {
    for role in [Role::Client, Role::Server] {
        let root135 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root135.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let mut receiver = channel(role, &budget);
        receiver.install_security_token(token(1), &ByteString::null())?;
        let bytes = wire(&receiver, 1)?;
        let expired = Instant::now() - std::time::Duration::from_millis(1);
        let timing = &mut receiver
            .tokens
            .entries
            .get_mut(&1)
            .ok_or(StatusCode::BadInternalError)?
            .timing;
        timing.send_until = expired;
        timing.accept_until = expired;
        let received = ReceivedChunk::from_bytes(bytes, &budget)?;
        assert_eq!(
            receiver
                .receive_chunk(received, &mut None)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadSecureChannelTokenUnknown)
        );
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// A validated newer generation retires older receive material.
#[test]
fn token_lifecycle_new_token_retires_old_receive_for_each_role() -> Result<(), StatusCode> {
    for role in [Role::Client, Role::Server] {
        let root136 = ByteBudget::control_bytes().expect("test root layout");
        let budget =
            ByteBudget::try_new(root136.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission");
        let mut sender = channel(Role::Client, &budget);
        let mut receiver = channel(role, &budget);
        sender.install_security_token(token(1), &ByteString::null())?;
        receiver.install_security_token(token(1), &ByteString::null())?;
        let old_wire = wire(&sender, 1)?;
        sender.install_security_token(token(2), &ByteString::null())?;
        receiver.install_security_token(token(2), &ByteString::null())?;
        let new_wire = wire(&sender, 1)?;
        drop(receiver.receive_chunk(ReceivedChunk::from_bytes(new_wire, &budget)?, &mut None)?);
        assert_eq!(
            receiver
                .receive_chunk(ReceivedChunk::from_bytes(old_wire, &budget)?, &mut None)
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadSecureChannelTokenUnknown)
        );
        drop(sender);
        drop(receiver);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

/// Installation alone cannot select the Server outbound renewal material.
#[test]
fn token_lifecycle_server_delays_new_outbound_until_peer_uses_it() -> Result<(), StatusCode> {
    let root137 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root137.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let mut server = channel(Role::Server, &budget);
    server.install_security_token(token(1), &ByteString::null())?;
    server.install_security_token(token(2), &ByteString::null())?;
    let header = server.make_security_header(MessageChunkType::Message, &budget)?;
    assert!(matches!(header.deref(), SecurityHeader::Symmetric(h) if h.token_id == 1));
    drop(header);
    drop(server);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn deprecated_policies_cannot_replace_an_installed_token() -> Result<(), StatusCode> {
    for role in [Role::Client, Role::Server] {
        for mode in [
            MessageSecurityMode::Sign,
            MessageSecurityMode::SignAndEncrypt,
        ] {
            for policy in [SecurityPolicy::Basic128Rsa15, SecurityPolicy::Basic256] {
                let mut channel = SecureChannel::new_no_certificate_store(role);
                channel.install_security_token(token(1), &ByteString::null())?;
                channel.set_security_mode(mode);
                channel.set_security_policy(policy);
                let nonce = ByteString::from(vec![4; policy.secure_channel_nonce_length()]);
                assert_eq!(
                    channel.install_security_token(token(2), &nonce),
                    Err(StatusCode::BadSecurityPolicyRejected)
                );
                assert_eq!(channel.token_id(), 1);
                assert_eq!(
                    wire(&channel, 1),
                    Err(StatusCode::BadSecurityPolicyRejected)
                );
            }
        }
    }
    Ok(())
}

/// Exercise every supported RSA policy in both symmetric modes, plus None.
fn modes() -> impl Iterator<Item = (MessageSecurityMode, SecurityPolicy)> {
    std::iter::once((MessageSecurityMode::None, SecurityPolicy::None)).chain(
        [
            SecurityPolicy::Basic256Sha256,
            SecurityPolicy::Aes128Sha256RsaOaep,
            SecurityPolicy::Aes256Sha256RsaPss,
        ]
        .into_iter()
        .flat_map(|policy| {
            [
                MessageSecurityMode::Sign,
                MessageSecurityMode::SignAndEncrypt,
            ]
            .into_iter()
            .map(move |mode| (mode, policy))
        }),
    )
}

/// Reciprocal nonces generate the real native directional keys in one domain.
fn pair(
    role: Role,
    mode: MessageSecurityMode,
    policy: SecurityPolicy,
    budget: &ByteBudget,
) -> Result<(SecureChannel, SecureChannel), StatusCode> {
    let mut sender = channel(Role::Client, budget);
    let mut receiver = channel(role, budget);
    let length = policy.secure_channel_nonce_length();
    sender.set_security_mode(mode);
    receiver.set_security_mode(mode);
    sender.set_security_policy(policy);
    receiver.set_security_policy(policy);
    sender.set_local_nonce(&vec![3; length])?;
    receiver.set_local_nonce(&vec![4; length])?;
    sender.install_security_token(token(1), &ByteString::from(vec![4; length]))?;
    receiver.install_security_token(token(1), &ByteString::from(vec![3; length]))?;
    Ok((sender, receiver))
}

/// Rotate actual material before issuing the next distinct token on both sides.
fn renew(
    sender: &mut SecureChannel,
    receiver: &mut SecureChannel,
    id: u32,
) -> Result<(), StatusCode> {
    let length = sender.security_policy().secure_channel_nonce_length();
    sender.set_local_nonce(&vec![5; length])?;
    receiver.set_local_nonce(&vec![6; length])?;
    sender.install_security_token(token(id), &ByteString::from(vec![6; length]))?;
    receiver.install_security_token(token(id), &ByteString::from(vec![5; length]))?;
    Ok(())
}

/// Every supported symmetric mode follows the same role-specific transition.
#[test]
fn token_lifecycle_all_modes_promote_only_the_validated_new_generation() -> Result<(), StatusCode> {
    for (mode, policy) in modes() {
        for role in [Role::Client, Role::Server] {
            let root138 = ByteBudget::control_bytes().expect("test root layout");
            let budget =
                ByteBudget::try_new(root138.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission");
            let (mut sender, mut receiver) = pair(role, mode, policy, &budget)?;
            let first = SequenceNumberHandle::new(policy.legacy_sequence_numbers()).current();
            let old = wire(&sender, first)?;
            renew(&mut sender, &mut receiver, 2)?;
            let header = receiver.make_security_header(MessageChunkType::Message, &budget)?;
            assert!(matches!(header.deref(), SecurityHeader::Symmetric(h)
                if h.token_id == if role == Role::Server { 1 } else { 2 }));
            drop(header);
            let mut sequence = None;
            drop(receiver.receive_chunk(
                ReceivedChunk::from_bytes(wire(&sender, first)?, &budget)?,
                &mut sequence,
            )?);
            let header = receiver.make_security_header(MessageChunkType::Message, &budget)?;
            assert!(matches!(header.deref(), SecurityHeader::Symmetric(h) if h.token_id == 2));
            drop(header);
            assert_eq!(
                receiver
                    .receive_chunk(ReceivedChunk::from_bytes(old, &budget)?, &mut sequence)
                    .err()
                    .map(|e| e.status()),
                Some(StatusCode::BadSecureChannelTokenUnknown),
                "{role:?}/{mode:?}/{policy:?}"
            );
            drop(sender);
            drop(receiver);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
    }
    Ok(())
}

/// A correctly authenticated but out-of-sequence message cannot retire valid old material.
#[test]
fn token_lifecycle_sequence_refusal_preserves_old_token_in_every_mode() -> Result<(), StatusCode> {
    for (mode, policy) in modes() {
        for role in [Role::Client, Role::Server] {
            let root139 = ByteBudget::control_bytes().expect("test root layout");
            let budget =
                ByteBudget::try_new(root139.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission");
            let (mut sender, mut receiver) = pair(role, mode, policy, &budget)?;
            let first = SequenceNumberHandle::new(policy.legacy_sequence_numbers()).current();
            let old = wire(&sender, first)?;
            renew(&mut sender, &mut receiver, 2)?;
            let mut sequence = None;
            assert_eq!(
                receiver
                    .receive_chunk(
                        ReceivedChunk::from_bytes(wire(&sender, 4096)?, &budget)?,
                        &mut sequence
                    )
                    .err()
                    .map(|e| e.status()),
                Some(StatusCode::BadSequenceNumberInvalid)
            );
            assert!(sequence.is_none());
            drop(receiver.receive_chunk(ReceivedChunk::from_bytes(old, &budget)?, &mut sequence)?);
            drop(receiver.receive_chunk(
                ReceivedChunk::from_bytes(wire(&sender, first + 1)?, &budget)?,
                &mut sequence,
            )?);
            drop(sender);
            drop(receiver);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
    }
    Ok(())
}

/// Failed authentication never publishes a new-token observation.
#[test]
fn token_lifecycle_failed_security_cannot_retire_old_material() -> Result<(), StatusCode> {
    for (mode, policy) in modes().filter(|(mode, _)| *mode != MessageSecurityMode::None) {
        for role in [Role::Client, Role::Server] {
            let root140 = ByteBudget::control_bytes().expect("test root layout");
            let budget =
                ByteBudget::try_new(root140.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission");
            let (mut sender, mut receiver) = pair(role, mode, policy, &budget)?;
            let first = SequenceNumberHandle::new(policy.legacy_sequence_numbers()).current();
            let old = wire(&sender, first)?;
            renew(&mut sender, &mut receiver, 2)?;
            let mut corrupt = wire(&sender, first)?;
            *corrupt.last_mut().ok_or(StatusCode::BadInternalError)? ^= 1;
            let mut sequence = None;
            assert_eq!(
                receiver
                    .receive_chunk(ReceivedChunk::from_bytes(corrupt, &budget)?, &mut sequence)
                    .err()
                    .map(|e| e.status()),
                Some(StatusCode::BadSecurityChecksFailed)
            );
            drop(receiver.receive_chunk(ReceivedChunk::from_bytes(old, &budget)?, &mut sequence)?);
            drop(sender);
            drop(receiver);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
    }
    Ok(())
}

/// Client-only receive grace cannot extend the Server receive lifetime.
#[test]
fn token_lifecycle_only_client_receives_the_expired_token_grace() -> Result<(), StatusCode> {
    for (mode, policy) in modes() {
        for role in [Role::Client, Role::Server] {
            let root141 = ByteBudget::control_bytes().expect("test root layout");
            let budget =
                ByteBudget::try_new(root141.checked_add(1024 * 1024).expect("test quota total"))
                    .expect("test budget admission");
            let (sender, mut receiver) = pair(role, mode, policy, &budget)?;
            let first = SequenceNumberHandle::new(policy.legacy_sequence_numbers()).current();
            let bytes = wire(&sender, first)?;
            let entry = receiver
                .tokens
                .entries
                .get_mut(&1)
                .ok_or(StatusCode::BadInternalError)?;
            entry.timing.send_until = Instant::now() - std::time::Duration::from_secs(1);
            entry.timing.accept_until = Instant::now() + std::time::Duration::from_secs(1);
            let result =
                receiver.receive_chunk(ReceivedChunk::from_bytes(bytes, &budget)?, &mut None);
            if role == Role::Client {
                drop(result?);
            } else {
                assert_eq!(
                    result.err().map(|e| e.status()),
                    Some(StatusCode::BadSecureChannelTokenUnknown)
                );
            }
            drop(sender);
            drop(receiver);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
    }
    Ok(())
}

/// A full original aggregate prevents None table allocation and can later recover.
#[test]
fn token_lifecycle_none_table_refuses_before_allocation_and_then_recovers() -> Result<(), StatusCode>
{
    let root142 = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root142.checked_add(4096).expect("test quota total"))
        .expect("test budget admission");
    let mut owner = channel(Role::Server, &budget);
    let pressure = budget
        .reserve(budget.limit() - budget.used_bytes())
        .ok_or(StatusCode::BadInternalError)?;
    assert_eq!(
        owner.install_security_token(token(1), &ByteString::null()),
        Err(StatusCode::BadEncodingLimitsExceeded)
    );
    assert_eq!(owner.tokens.entries.allocation_size(), 0);
    assert_eq!(owner.token_id(), 0);
    drop(pressure);
    owner.install_security_token(token(1), &ByteString::null())?;
    assert!(budget.used_bytes() > root142);
    owner.clear_security_token();
    assert_eq!(budget.used_bytes(), root142);
    Ok(())
}

/// Drain an ordinary native response through the actual sequence and I/O owner.
async fn send_token(
    queue: &mut SendBuffer,
    channel: &SecureChannel,
    id: u32,
) -> Result<u32, Box<dyn std::error::Error>> {
    let response: ResponseMessage = ReadResponse::default().into();
    queue.write(id, response, channel)?;
    queue.encode_next_chunk(channel)?;
    let mut output = Vec::new();
    while queue.can_read() {
        queue.read_into_async(&mut output, channel).await?;
    }
    Ok(u32::from_le_bytes(
        output
            .get(12..16)
            .ok_or("missing actual native token header")?
            .try_into()?,
    ))
}

/// Late eligible traffic cannot roll back a token already selected and sent after expiry.
#[tokio::test]
async fn token_lifecycle_late_peer_data_keeps_the_expiry_selected_outbound_generation(
) -> Result<(), Box<dyn std::error::Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let (mut peer, mut server) = pair(
        Role::Server,
        MessageSecurityMode::None,
        SecurityPolicy::None,
        &budget,
    )?;
    renew(&mut peer, &mut server, 2)?;
    // This message was sent before the Client learned the third token.
    let delayed = wire(&peer, 1)?;
    renew(&mut peer, &mut server, 3)?;
    server
        .tokens
        .entries
        .get_mut(&1)
        .ok_or(StatusCode::BadInternalError)?
        .timing
        .send_until = Instant::now() - std::time::Duration::from_millis(1);
    let mut queue = SendBuffer::new(8192, 65536, 4, true);
    assert_eq!(send_token(&mut queue, &server, 1).await?, 3);
    drop(server.receive_chunk(ReceivedChunk::from_bytes(delayed, &budget)?, &mut None)?);
    let next = send_token(&mut queue, &server, 2).await;
    assert!(
        next.is_ok(),
        "valid delayed peer traffic must not retire the healthy writer: {next:?}"
    );
    assert_eq!(next?, 3);
    drop(queue);
    drop(peer);
    drop(server);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

/// Issuance order, rather than numeric token order, controls multiple unobserved renewals.
#[tokio::test]
async fn token_lifecycle_multiple_unobserved_tokens_preserve_issuance_and_receive_order(
) -> Result<(), Box<dyn std::error::Error>> {
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
            .expect("test budget admission")
    };
    let (mut peer, mut server) = pair(
        Role::Server,
        MessageSecurityMode::None,
        SecurityPolicy::None,
        &budget,
    )?;
    let retired = wire(&peer, 3)?;
    renew(&mut peer, &mut server, 7)?;
    let intermediate = wire(&peer, 1)?;
    renew(&mut peer, &mut server, 2)?;
    let latest = wire(&peer, 2)?;
    let mut sequence = None;
    let mut queue = SendBuffer::new(8192, 65536, 4, true);
    assert_eq!(send_token(&mut queue, &server, 1).await?, 1);
    drop(server.receive_chunk(
        ReceivedChunk::from_bytes(intermediate, &budget)?,
        &mut sequence,
    )?);
    assert_eq!(send_token(&mut queue, &server, 2).await?, 7);
    assert_eq!(
        server
            .receive_chunk(ReceivedChunk::from_bytes(retired, &budget)?, &mut sequence)
            .err()
            .map(|e| e.status()),
        Some(StatusCode::BadSecureChannelTokenUnknown)
    );
    drop(server.receive_chunk(ReceivedChunk::from_bytes(latest, &budget)?, &mut sequence)?);
    assert_eq!(send_token(&mut queue, &server, 3).await?, 2);
    drop(queue);
    drop(peer);
    drop(server);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
