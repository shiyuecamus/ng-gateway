//! These tests are specifically testing secure channel behaviour of signing, encrypting, decrypting and verifying
//! chunks containing messages

use opcua_crypto::SecurityPolicy;
use opcua_types::{DataValue, ReadResponse};
use tracing::{error, trace};

use crate::{
    comms::{
        chunker::*,
        message_chunk::{MessageChunk, MessageChunkType},
        sequence_number::SequenceNumberHandle,
    },
    tests::*,
    Message,
};

#[test]
fn native_encode_security_matrix_respects_complete_wire_limit_and_exact_body_boundary(
) -> Result<(), Box<dyn std::error::Error>> {
    for (mode, policy) in [
        (MessageSecurityMode::None, SecurityPolicy::None),
        (MessageSecurityMode::Sign, SecurityPolicy::Basic256Sha256),
        (
            MessageSecurityMode::SignAndEncrypt,
            SecurityPolicy::Basic256Sha256,
        ),
        (
            MessageSecurityMode::Sign,
            SecurityPolicy::Aes128Sha256RsaOaep,
        ),
        (
            MessageSecurityMode::SignAndEncrypt,
            SecurityPolicy::Aes128Sha256RsaOaep,
        ),
        (
            MessageSecurityMode::Sign,
            SecurityPolicy::Aes256Sha256RsaPss,
        ),
        (
            MessageSecurityMode::SignAndEncrypt,
            SecurityPolicy::Aes256Sha256RsaPss,
        ),
    ] {
        let (sender, receiver) = if policy == SecurityPolicy::None {
            (
                make_secure_channel(mode, policy, vec![], vec![]),
                make_secure_channel(mode, policy, vec![], vec![]),
            )
        } else {
            make_secure_channels(mode, policy)
        };
        let body_capacity =
            MessageChunk::body_size_from_message_size(MessageChunkType::Message, &sender, 8192)?;
        for delta in [-1_i32, 0, 1] {
            let mut response = ReadResponse {
                results: Some(vec![DataValue::value_only(UAString::from(""))]),
                ..Default::default()
            };
            let empty: crate::ResponseMessage = response.clone().into();
            let context = ContextOwned::new_default(
                opcua_types::namespaces::NamespaceMap::try_default()
                    .expect("test namespace root admission"),
                opcua_types::DecodingOptions::default(),
            );
            let ctx = context.context();
            let overhead = empty.byte_len(&ctx) + empty.type_id().byte_len(&ctx);
            let desired = body_capacity
                .checked_add_signed(delta as isize)
                .ok_or("fixture size overflow")?;
            let length = desired
                .checked_sub(overhead)
                .ok_or("fixture body too short")?;
            response.results = Some(vec![DataValue::value_only(UAString::from(
                "x".repeat(length),
            ))]);
            let response: crate::ResponseMessage = response.into();
            let chunks = Chunker::encode(
                SequenceNumberHandle::new(true),
                1,
                desired,
                8192,
                2,
                &sender,
                &response,
            )?;
            assert_eq!(
                chunks.len(),
                if delta > 0 { 2 } else { 1 },
                "{mode:?}/{policy:?}/{delta}"
            );
            let mut plain = Vec::new();
            for chunk in &chunks {
                let size = sender.encoded_chunk_size(chunk, chunks.security_header())?;
                assert!(size <= 8192, "{mode:?}/{policy:?}: {size}");
                let mut wire = vec![0u8; size];
                assert_eq!(
                    sender.apply_security(
                        chunk,
                        chunks.security_header(),
                        &mut crate::comms::secure_channel::SecurityWork::new(
                            sender.context().allocation_budget()
                        ),
                        &mut wire
                    )?,
                    size
                );
                let frame_size = u32::from_le_bytes(wire[4..8].try_into()?);
                assert_eq!(frame_size as usize, size);
                let decoded = receiver
                    .verify_received(
                        ReceivedChunk::from_bytes(wire, receiver.context().allocation_budget())
                            .expect("admitted reference ciphertext"),
                    )
                    .map(|(chunk, _)| chunk)?;
                assert_eq!(decoded.data, chunk.data);
                plain.push(decoded);
            }
            let decoded = Chunker::decode::<crate::ResponseMessage>(
                plain.iter().map(AsRef::as_ref),
                &receiver,
                None,
            )?;
            assert_eq!(decoded.as_ref(), &response);
        }
    }
    Ok(())
}

#[test]
fn native_encode_asymmetric_mixed_key_widths_fit_one_final_control_chunk(
) -> Result<(), Box<dyn std::error::Error>> {
    let small = make_test_cert_2048();
    let large = make_test_cert_4096();
    for (local, remote) in [(&small, &large), (&large, &small)] {
        for policy in [
            SecurityPolicy::Basic256Sha256,
            SecurityPolicy::Aes128Sha256RsaOaep,
            SecurityPolicy::Aes256Sha256RsaPss,
        ] {
            for mode in [
                MessageSecurityMode::Sign,
                MessageSecurityMode::SignAndEncrypt,
            ] {
                let mut sender = SecureChannel::new_no_certificate_store(Role::Server);
                sender.set_security_mode(mode);
                sender.set_security_policy(policy);
                sender.set_cert(Some(local.0.clone()));
                sender.set_private_key(Some(local.1.clone()));
                sender.set_remote_cert(Some(remote.0.clone()));
                let capacity = MessageChunk::body_size_from_message_size(
                    MessageChunkType::OpenSecureChannel,
                    &sender,
                    8192,
                )?;
                let mut response = make_open_secure_channel_response();
                response.server_nonce = ByteString::from(Vec::<u8>::new());
                let empty: crate::ResponseMessage = response.clone().into();
                let context = ContextOwned::new_default(
                    opcua_types::namespaces::NamespaceMap::try_default()
                        .expect("test namespace root admission"),
                    opcua_types::DecodingOptions::default(),
                );
                let ctx = context.context();
                let overhead = empty.byte_len(&ctx) + empty.type_id().byte_len(&ctx);
                response.server_nonce = ByteString::from(vec![
                    7;
                    capacity
                        .checked_sub(overhead)
                        .ok_or("invalid OPN fixture")?
                ]);
                let response: crate::ResponseMessage = response.into();
                let chunks = Chunker::encode(
                    SequenceNumberHandle::new(true),
                    1,
                    capacity,
                    8192,
                    1,
                    &sender,
                    &response,
                )?;
                assert_eq!(chunks.len(), 1);
                let chunk = &chunks[0];
                let size = sender.encoded_chunk_size(chunk, chunks.security_header())?;
                assert!(size <= 8192, "{mode:?}/{policy:?}: {size}");
                let mut too_short = vec![0; size - 1];
                assert_eq!(
                    sender.apply_security(
                        chunk,
                        chunks.security_header(),
                        &mut crate::comms::secure_channel::SecurityWork::new(
                            sender.context().allocation_budget()
                        ),
                        &mut too_short
                    ),
                    Err(StatusCode::BadEncodingLimitsExceeded)
                );
                let mut wire = vec![0; size];
                assert_eq!(
                    sender.apply_security(
                        chunk,
                        chunks.security_header(),
                        &mut crate::comms::secure_channel::SecurityWork::new(
                            sender.context().allocation_budget()
                        ),
                        &mut wire
                    )?,
                    size
                );
                assert_eq!(&wire[..4], b"OPNF");
                sender.set_cert(Some(remote.0.clone()));
                sender.set_private_key(Some(remote.1.clone()));
                sender.set_remote_cert(Some(local.0.clone()));
                assert_eq!(
                    sender
                        .verify_received(
                            ReceivedChunk::from_bytes(wire, sender.context().allocation_budget())
                                .expect("admitted reference ciphertext")
                        )
                        .map(|(chunk, _)| chunk)?
                        .data,
                    chunk.data
                );
            }
        }
    }
    Ok(())
}

fn test_symmetric_encrypt_decrypt<T: Message + PartialEq + Debug>(
    message: T,
    security_mode: MessageSecurityMode,
    security_policy: SecurityPolicy,
) {
    let (secure_channel1, secure_channel2) = make_secure_channels(security_mode, security_policy);

    let chunks = Chunker::encode(
        SequenceNumberHandle::new(true),
        1,
        0,
        0,
        0,
        &secure_channel1,
        &message,
    )
    .unwrap();
    assert_eq!(chunks.len(), 1);

    {
        let chunk = &chunks[0];

        let mut encrypted_data = vec![0u8; chunk.data.len() + 4096];
        let encrypted_size = secure_channel1
            .apply_security(
                chunk,
                chunks.security_header(),
                &mut crate::comms::secure_channel::SecurityWork::new(
                    secure_channel1.context().allocation_budget(),
                ),
                &mut encrypted_data[..],
            )
            .unwrap();
        trace!("Result of applying security = {}", encrypted_size);

        // Decrypted message should identical to original with same length and
        // no signature or padding
        let chunk2 = secure_channel2
            .verify_received(
                ReceivedChunk::from_bytes(
                    encrypted_data[..encrypted_size].to_vec(),
                    secure_channel2.context().allocation_budget(),
                )
                .expect("admitted reference ciphertext"),
            )
            .map(|(chunk, _)| chunk)
            .unwrap();

        assert_eq!(&chunk.data, &chunk2.data);
    }

    let message2 = Chunker::decode::<T>(chunks.iter(), &secure_channel2, None).unwrap();
    assert_eq!(&message, message2.as_ref());
}

fn test_asymmetric_encrypt_decrypt(
    message: impl Message + PartialEq + Debug,
    security_mode: MessageSecurityMode,
    security_policy: SecurityPolicy,
) {
    // Do the test twice using a large key to a small key and vice versa so any issues with padding,
    // extra padding are caught in both directions.
    for i in 0..2 {
        // Create a cert and private key pretending to be us and them. Keysizes are different to shake out issues with
        // signature lengths. Encrypting key will be 4096 bits to test extra padding functionality.
        let (our_cert, our_key) = if i == 0 {
            make_test_cert_4096()
        } else {
            make_test_cert_2048()
        };
        let (their_cert, their_key) = if i == 0 {
            make_test_cert_2048()
        } else {
            make_test_cert_4096()
        };

        let mut secure_channel = SecureChannel::new_no_certificate_store(Role::Server);
        secure_channel.set_security_mode(security_mode);
        secure_channel.set_security_policy(security_policy);

        // First we shall sign with our private key and encrypt with their public.
        secure_channel.set_cert(Some(our_cert));
        secure_channel.set_remote_cert(Some(their_cert));
        secure_channel.set_private_key(Some(our_key));

        let chunks = Chunker::encode(
            SequenceNumberHandle::new(true),
            1,
            0,
            0,
            0,
            &secure_channel,
            &message,
        )
        .unwrap();
        assert_eq!(chunks.len(), 1);

        let chunk = &chunks[0];

        let mut encrypted_data = vec![0u8; chunk.data.len() + 4096];
        let encrypted_size = secure_channel
            .apply_security(
                chunk,
                chunks.security_header(),
                &mut crate::comms::secure_channel::SecurityWork::new(
                    secure_channel.context().allocation_budget(),
                ),
                &mut encrypted_data[..],
            )
            .unwrap();
        trace!("Result of applying security = {}", encrypted_size);

        // Now we shall try to decrypt what has been encrypted by flipping the keys around
        let tmp = secure_channel.cert();
        let remote_cert = secure_channel.remote_cert();
        secure_channel.set_cert(remote_cert);
        secure_channel.set_remote_cert(tmp);
        secure_channel.set_private_key(Some(their_key));

        // Compare up to original length
        let chunk2 = secure_channel
            .verify_received(
                ReceivedChunk::from_bytes(
                    encrypted_data[..encrypted_size].to_vec(),
                    secure_channel.context().allocation_budget(),
                )
                .expect("admitted reference ciphertext"),
            )
            .map(|(chunk, _)| chunk)
            .unwrap();
        assert_eq!(chunk.data.len(), chunk2.data.len());
        assert_eq!(&chunk.data, &chunk2.data);
    }
}

//

#[test]
#[cfg(not(coverage))]
fn asymmetric_sign_and_encrypt_message_chunk_aes128_sha256_rsa_oaep() {
    use crate::ResponseMessage;

    let _ = Test::setup();
    error!("asymmetric_sign_and_encrypt_message_chunk_aes128_sha256_rsa_oaep");
    let m: ResponseMessage = make_open_secure_channel_response().into();
    test_asymmetric_encrypt_decrypt(
        m,
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Aes128Sha256RsaOaep,
    );
}

#[test]
#[cfg(not(coverage))]
fn asymmetric_sign_and_encrypt_message_chunk_aes256_sha256_rsa_pss() {
    use crate::ResponseMessage;

    let _ = Test::setup();
    error!("asymmetric_sign_and_encrypt_message_chunk_aes256_sha256_rsa_pss");
    let m: ResponseMessage = make_open_secure_channel_response().into();
    test_asymmetric_encrypt_decrypt(
        m,
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Aes256Sha256RsaPss,
    );
}

#[test]
#[cfg(not(coverage))]
fn asymmetric_sign_and_encrypt_message_chunk_basic256sha256() {
    use crate::ResponseMessage;

    let _ = Test::setup();
    error!("asymmetric_sign_and_encrypt_message_chunk_basic256sha256");
    let m: ResponseMessage = make_open_secure_channel_response().into();
    test_asymmetric_encrypt_decrypt(
        m,
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Basic256Sha256,
    );
}

/// Create a message, encode it to a chunk, sign the chunk, verify the signature and decode back to message
#[test]
fn symmetric_sign_message_chunk_aes128_sha256_rsa_oaep() {
    let _ = Test::setup();
    error!("symmetric_sign_message_chunk_aes128_sha256_rsa_oaep");
    test_symmetric_encrypt_decrypt(
        make_sample_message(),
        MessageSecurityMode::Sign,
        SecurityPolicy::Aes128Sha256RsaOaep,
    );
}

#[test]
fn symmetric_sign_message_chunk_aes256_sha256_rsa_pss() {
    let _ = Test::setup();
    error!("symmetric_sign_message_chunk_aes256_sha256_rsa_pss");
    test_symmetric_encrypt_decrypt(
        make_sample_message(),
        MessageSecurityMode::Sign,
        SecurityPolicy::Aes256Sha256RsaPss,
    );
}

#[test]
fn symmetric_sign_message_chunk_basic256sha256() {
    let _ = Test::setup();
    error!("symmetric_sign_message_chunk_basic256sha256");
    test_symmetric_encrypt_decrypt(
        make_sample_message(),
        MessageSecurityMode::Sign,
        SecurityPolicy::Basic256Sha256,
    );
}

/// Create a message, encode it to a chunk, sign the chunk, encrypt, decrypt, verify the signature and decode back to message
#[test]
fn symmetric_sign_and_encrypt_message_chunk_aes128_sha256_rsa_oaep() {
    let _ = Test::setup();
    error!("symmetric_sign_and_encrypt_message_chunk_aes128_sha256_rsa_oaep");
    test_symmetric_encrypt_decrypt(
        make_sample_message(),
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Aes128Sha256RsaOaep,
    );
}

/// Create a message, encode it to a chunk, sign the chunk, encrypt, decrypt, verify the signature and decode back to message
#[test]
fn symmetric_sign_and_encrypt_message_chunk_aes256_sha256_rsa_pss() {
    let _ = Test::setup();
    error!("symmetric_sign_and_encrypt_message_chunk_aes256_sha256_rsa_pss");
    test_symmetric_encrypt_decrypt(
        make_sample_message(),
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Aes256Sha256RsaPss,
    );
}

/// Create a message, encode it to a chunk, sign the chunk, encrypt, decrypt, verify the signature and decode back to message
#[test]
fn symmetric_sign_and_encrypt_message_chunk_basic256sha256() {
    let _ = Test::setup();
    error!("symmetric_sign_and_encrypt_message_chunk_basic256sha256");
    test_symmetric_encrypt_decrypt(
        make_sample_message(),
        MessageSecurityMode::SignAndEncrypt,
        SecurityPolicy::Basic256Sha256,
    );
}
