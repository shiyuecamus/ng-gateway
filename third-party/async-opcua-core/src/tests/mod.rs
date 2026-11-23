#![cfg_attr(coverage, allow(unused))]

mod env_expansion;

use std::{cmp::PartialEq, fmt::Debug, io::Cursor};

use opcua_crypto::rsa_key::PrivateKey;
use opcua_crypto::{SecurityPolicy, X509Data, X509};
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    status_code::StatusCode, BinaryDecodable, BinaryEncodable, ByteString, ChannelSecurityToken,
    ContextOwned, DateTime, DiagnosticBits, DiagnosticInfo, GetEndpointsRequest,
    MessageSecurityMode, OpenSecureChannelResponse, RequestHeader, ResponseHeader, UAString,
};

use crate::{
    comms::received_chunk::ReceivedChunk,
    comms::secure_channel::{Role, SecureChannel},
    messages::OutboundMessage,
    RequestMessage,
};

pub(crate) fn serialize_test_and_return<T>(value: T) -> T
where
    T: BinaryEncodable + BinaryDecodable + Debug + PartialEq,
{
    // Ask the struct for its byte length
    let ctx_r = ContextOwned::new_default(
        opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission"),
        opcua_types::DecodingOptions::default(),
    );
    let ctx = ctx_r.context();
    let byte_len = value.byte_len(&ctx);
    let mut stream = Cursor::new(vec![0u8; byte_len]);

    // Encode to stream
    let start_pos = stream.position();
    value.encode(&mut stream, &ctx).expect("Encoding failed");
    let end_pos = stream.position();

    // Test that the position matches the byte_len
    assert_eq!((end_pos - start_pos) as usize, byte_len);

    let actual = stream.into_inner();
    println!("value = {value:?}");
    println!("encoded bytes = {actual:?}");
    let mut stream = Cursor::new(actual);

    let new_value: T = T::decode(&mut stream, &ctx).unwrap();
    println!("new value = {new_value:?}");
    assert_eq!(value, new_value);
    new_value
}

pub(crate) fn serialize_test<T>(value: T)
where
    T: BinaryEncodable + BinaryDecodable + Debug + PartialEq,
{
    let _ = serialize_test_and_return(value);
}

/// Makes a secure channel
fn make_secure_channel(
    security_mode: MessageSecurityMode,
    security_policy: SecurityPolicy,
    local_nonce: Vec<u8>,
    remote_nonce: Vec<u8>,
) -> SecureChannel {
    let mut secure_channel = SecureChannel::new_no_certificate_store(Role::Server);
    secure_channel.set_security_mode(security_mode);
    secure_channel.set_security_policy(security_policy);
    secure_channel
        .set_local_nonce(&local_nonce)
        .expect("Valid fixture local nonce");
    secure_channel
        .install_security_token(
            ChannelSecurityToken {
                channel_id: 1,
                token_id: 1,
                created_at: DateTime::now(),
                revised_lifetime: 10000,
            },
            &ByteString::from(remote_nonce),
        )
        .expect("Supported admitted fixture key setup");
    secure_channel
}

/// Makes a pair of secure channels representing local and remote side to test crypto
fn make_secure_channels(
    security_mode: MessageSecurityMode,
    security_policy: SecurityPolicy,
) -> (SecureChannel, SecureChannel) {
    let length = security_policy.secure_channel_nonce_length();
    let local_nonce = (0..length).map(|index| index as u8).collect::<Vec<_>>();
    let remote_nonce = (0..length)
        .map(|index| (index + 16) as u8)
        .collect::<Vec<_>>();

    let secure_channel1 = make_secure_channel(
        security_mode,
        security_policy,
        local_nonce.clone(),
        remote_nonce.clone(),
    );
    let secure_channel2 = make_secure_channel(
        security_mode,
        security_policy,
        remote_nonce.clone(),
        local_nonce.clone(),
    );
    (secure_channel1, secure_channel2)
}

fn make_open_secure_channel_response() -> OpenSecureChannelResponse {
    OpenSecureChannelResponse {
        response_header: ResponseHeader {
            timestamp: DateTime::now(),
            request_handle: 444,
            service_result: StatusCode::BadProtocolVersionUnsupported,
            service_diagnostics: DiagnosticInfo::default(),
            string_table: None,
            additional_header: ExtensionObject::null(),
        },
        server_protocol_version: 0,
        security_token: ChannelSecurityToken {
            channel_id: 1,
            token_id: 2,
            created_at: DateTime::now(),
            revised_lifetime: 777,
        },
        server_nonce: ByteString::null(),
    }
}

#[test]
fn secure_channel_none_security_generates_null_local_nonce() {
    let mut secure_channel = SecureChannel::new_no_certificate_store(Role::Server);
    secure_channel.set_security_policy(SecurityPolicy::None);
    secure_channel.set_security_mode(MessageSecurityMode::None);

    secure_channel
        .create_random_nonce()
        .expect("Valid fixture policy nonce");

    assert!(secure_channel.local_nonce().is_empty());
    assert_eq!(
        secure_channel.local_nonce_as_byte_string(),
        ByteString::null()
    );
}

#[test]
fn secure_channel_secure_policy_generates_policy_sized_local_nonce() {
    let security_policy = SecurityPolicy::Basic256Sha256;
    let mut secure_channel = SecureChannel::new_no_certificate_store(Role::Server);
    secure_channel.set_security_policy(security_policy);
    secure_channel.set_security_mode(MessageSecurityMode::SignAndEncrypt);

    secure_channel
        .create_random_nonce()
        .expect("Valid fixture policy nonce");

    assert_eq!(
        secure_channel.local_nonce().len(),
        security_policy.secure_channel_nonce_length()
    );
    assert!(!secure_channel
        .local_nonce_as_byte_string()
        .is_null_or_empty());
}

fn make_sample_message() -> RequestMessage {
    GetEndpointsRequest {
        request_header: RequestHeader {
            authentication_token: 99u32.into(),
            timestamp: DateTime::now(),
            request_handle: 1,
            return_diagnostics: DiagnosticBits::empty(),
            audit_entry_id: UAString::null(),
            timeout_hint: 123456,
            additional_header: ExtensionObject::null(),
        },
        endpoint_url: UAString::null(),
        locale_ids: None,
        profile_uris: None,
    }
    .into()
}

fn make_test_cert(key_size: u32) -> (X509, PrivateKey) {
    const APPLICATION_URI: &str = "urn:testapplication";
    const APPLICATION_HOSTNAME: &str = "testhost";
    let args = X509Data {
        key_size,
        common_name: "x".to_string(),
        organization: "x.org".to_string(),
        organizational_unit: "x.org ops".to_string(),
        country: "EN".to_string(),
        state: "London".to_string(),
        alt_host_names: vec![
            APPLICATION_URI.to_string(),
            "foo".to_string(),
            "foo2".to_string(),
            APPLICATION_HOSTNAME.to_string(),
            "foo3".to_string(),
        ]
        .into(),
        certificate_duration_days: 60,
    };
    let cert = X509::cert_and_pkey(&args, fixture_scope());
    cert.unwrap()
}

fn make_test_cert_2048() -> (X509, PrivateKey) {
    make_test_cert(2048)
}

fn make_test_cert_4096() -> (X509, PrivateKey) {
    make_test_cert(4096)
}

struct Test;

impl Test {
    fn setup() -> Test {
        Test {}
    }
}

mod chunk;
mod comms;
mod secure_channel;
mod services;
mod supported_message;

pub(crate) fn fixture_scope() -> opcua_types::admission::DecodeScope {
    opcua_types::admission::DecodeScope::new(&{
        let root =
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("test root layout");
        ng_gateway_runtime::admission::ByteBudget::try_new(
            root.checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                .expect("test quota total"),
        )
        .expect("test budget admission")
    })
}
