//! Actual TCP association tests using independently encoded named-type payloads.

use super::{NamedTypes, Shape};
use crate::{
    association::{budget, Link},
    config::{config_error, Limits, MmsConfig},
};
use acse::{
    Apdu, AssociateResponse, AssociateResult, Diagnostic, EntityName, External,
    Limits as AcseLimits,
};
use anyhow::{anyhow, Context, Error as AnyhowError, Result as AnyhowResult};
use ber::{DecodeBudget as BerDecodeBudget, Limits as BerLimits, Reader, Writer};
use bytes::Bytes;
use ng_gateway_sdk::southward::{
    transport::{noop::NoopSouthwardTransportMeter, stream::MeteredStream},
    types::CollectionType,
};
use ng_proto_iec61850::{
    acse::codec as acse,
    asn1::{EmbeddedValue, ObjectIdentifier},
    ber::{self, EncodeLimits},
    mms::codec::{ObjectName, TypeSpecification},
    presentation::codec as presentation,
    session::codec as session,
    transport::{Connect, Tpdu, TpduSize},
};
use presentation::{
    ConnectAccept, ContextResult, Limits as PresentationLimits, Pdv, Ppdu, Service, UserData,
};
use session::{
    Connection, DecodeBudget, EncodeBudget, EncodeLimits as SessionEncodeLimits,
    Limits as SessionLimits, Spdu,
};
use std::{
    borrow::Cow,
    str as std_str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

/// Read immutable pyasn1 0.6.4 payloads; no product encoder supplies MMS responses.
fn vector(name: &str) -> AnyhowResult<Vec<u8>> {
    let value = include_str!(
        "../../../../ng-gateway-protocols/iec61850/tests/fixtures/mms_named_type_vectors.txt"
    )
    .lines()
    .find_map(|line| line.strip_prefix(&format!("{name}=")))
    .context("independent named-type vector absent")?;
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Ok(u8::from_str_radix(std_str::from_utf8(pair)?, 16)?))
        .collect()
}

/// Bound every test packet independently of the client's own frame decoder.
async fn packet(stream: &mut TcpStream) -> AnyhowResult<Tpdu> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).await?;
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if header[..2] != [3, 0] || !(7..=65535).contains(&length) {
        return Err(anyhow!("invalid test TPKT header"));
    }
    let mut body = vec![0; length - 4];
    stream.read_exact(&mut body).await?;
    Ok(Tpdu::decode(Bytes::from(body))?)
}

/// Envelope codecs are already independently tested; keep the MMS evidence raw.
async fn send(stream: &mut TcpStream, tsdu: Bytes) -> AnyhowResult<()> {
    stream
        .write_all(
            &Tpdu::Data {
                end_of_tsdu: true,
                payload: tsdu,
            }
            .encode_tpkt(TpduSize::Default)?,
        )
        .await?;
    Ok(())
}

/// Complete the real COTP/Session/Presentation/ACSE/MMS Initiate handshake.
async fn accept(stream: &mut TcpStream, supported: bool) -> AnyhowResult<()> {
    let Tpdu::ConnectionRequest(request) = packet(stream).await? else {
        return Err(anyhow!("expected COTP CR"));
    };
    stream
        .write_all(
            &Tpdu::ConnectionConfirm(Connect {
                destination_reference: request.source_reference,
                source_reference: 2,
                tpdu_size: request.tpdu_size,
                calling_selector: request.calling_selector,
                called_selector: request.called_selector,
            })
            .encode_tpkt(TpduSize::Default)?,
        )
        .await?;
    let Tpdu::Data {
        end_of_tsdu: true,
        payload,
    } = packet(stream).await?
    else {
        return Err(anyhow!("expected one CN segment"));
    };
    let Spdu::Connect(cn) =
        session::decode_tsdu(&payload, &mut DecodeBudget::new(SessionLimits::default())?)?
    else {
        return Err(anyhow!("expected Session CN"));
    };
    let initiate = vector(if supported {
        "native_initiate_supported"
    } else {
        "native_initiate_unsupported"
    })?;
    let mut decoded = BerDecodeBudget::new(BerLimits::default())?;
    let mut reader = Reader::new(&initiate, &mut decoded)?;
    let element = reader.read()?.context("empty Initiate vector")?;
    reader.finish()?;
    let aare = acse::encode(
        &Apdu::AssociateResponse(AssociateResponse {
            application_context: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 3])?,
            result: AssociateResult::Accepted,
            diagnostic: Diagnostic::User(0),
            responding: EntityName::default(),
            implementation_information: None,
            information: vec![External {
                direct_reference: None,
                indirect_reference: Some(3),
                descriptor: None,
                encoding: EmbeddedValue::SingleAsn1(element),
            }],
        }),
        AcseLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let mut decoded = BerDecodeBudget::new(BerLimits::default())?;
    let mut reader = Reader::new(&aare, &mut decoded)?;
    let element = reader.read()?.context("empty AARE")?;
    reader.finish()?;
    let transfer = ObjectIdentifier::new(&[0x51, 1])?;
    let cpa = presentation::encode(
        &Ppdu::ConnectAccept(ConnectAccept {
            responding_selector: None,
            results: vec![ContextResult::Accepted(transfer); 2],
            user_session_requirements: None,
            user_data: Some(UserData::Fully(vec![Pdv {
                transfer_syntax: None,
                context_id: 1,
                value: EmbeddedValue::SingleAsn1(element),
            }])),
        }),
        Service::ConnectAccepted,
        PresentationLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    let mut ac = Connection::duplex_v2(&cpa);
    ac.calling_selector = cn.calling_selector;
    ac.called_selector = cn.called_selector;
    send(
        stream,
        session::encode_tsdu(
            Spdu::Accept(ac),
            &mut EncodeBudget::new(SessionEncodeLimits::default())?,
        )?,
    )
    .await
}

/// Connect both owned endpoints without spawning a detached peer task.
async fn association(supported: bool) -> AnyhowResult<(Link, TcpStream, MmsConfig, Instant)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (client, (mut peer, _)) = tokio::try_join!(TcpStream::connect(address), listener.accept())?;
    let config: MmsConfig = serde_json::from_value(serde_json::json!({
         "transport":{"kind":"tcp","host":"127.0.0.1","port":address.port()}, "association":{}
    }))?;
    let mut link = Link::new(
        MeteredStream::new(client, Arc::new(NoopSouthwardTransportMeter)),
        &config,
        9,
        3000,
    )?;
    let deadline = Instant::now() + Duration::from_secs(3);
    tokio::try_join!(
        async {
            link.establish(
                &config,
                crate::association::Purpose::Acquisition(CollectionType::Collection),
                deadline,
                &CancellationToken::new(),
            )
            .await
            .map_err(AnyhowError::from)
        },
        accept(&mut peer, supported)
    )?;
    Ok((link, peer, config, deadline))
}

/// Compare the client's exact request to independent wire bytes, then return a raw response.
async fn exchange(peer: &mut TcpStream, scope: &str, response: &str) -> AnyhowResult<()> {
    let Tpdu::Data {
        end_of_tsdu: true,
        payload,
    } = packet(peer).await?
    else {
        return Err(anyhow!("expected named-type data segment"));
    };
    let Spdu::Data(data) =
        session::decode_tsdu(&payload, &mut DecodeBudget::new(SessionLimits::default())?)?
    else {
        return Err(anyhow!("expected Session data"));
    };
    let Ppdu::Data(UserData::Fully(values)) = presentation::decode(
        data,
        Service::Data { simple: false },
        PresentationLimits::default(),
        &mut budget()?,
    )?
    else {
        return Err(anyhow!("expected full Presentation data"));
    };
    let [pdv] = values.as_slice() else {
        return Err(anyhow!("wrong request PDV count"));
    };
    assert_eq!(pdv.context_id, 3);
    let EmbeddedValue::SingleAsn1(element) = &pdv.value else {
        return Err(anyhow!("expected MMS ASN.1"));
    };
    let mut encoded = Writer::new(EncodeLimits::default())?;
    encoded.element(element)?;
    assert_eq!(
        encoded.finish()?.as_ref(),
        vector(&format!("native_request_{scope}"))?
    );
    let response = vector(response)?;
    let mut decoded = BerDecodeBudget::new(BerLimits::default())?;
    let mut reader = Reader::new(&response, &mut decoded)?;
    let element = reader.read()?.context("empty independent response")?;
    reader.finish()?;
    let data = presentation::encode(
        &Ppdu::Data(UserData::Fully(vec![Pdv {
            transfer_syntax: None,
            context_id: 3,
            value: EmbeddedValue::SingleAsn1(element),
        }])),
        Service::Data { simple: false },
        PresentationLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )?;
    send(
        peer,
        session::encode_tsdu(
            Spdu::Data(&data),
            &mut EncodeBudget::new(SessionEncodeLimits::default())?,
        )?,
    )
    .await
}

/// A closed native association proves cached reads never issued another physical request.
async fn eof(peer: &mut TcpStream) -> AnyhowResult<()> {
    let mut byte = [0];
    assert_eq!(
        peer.read(&mut byte).await?,
        0,
        "unexpected additional physical request"
    );
    Ok(())
}

#[tokio::test]
async fn named_chain_uses_one_native_association_and_fetches_each_exact_scope_once(
) -> AnyhowResult<()> {
    timeout(Duration::from_secs(5), async {
        let (mut link, mut peer, config, deadline) = association(true).await?;
        let mut named = NamedTypes::new(&config.limits)?;
        let client = async {
            for _ in 0..8 {
                let shape = named
                    .with_type(
                        &mut link,
                        TypeSpecification::Named(ObjectName::Vmd(Cow::Borrowed("UInt32"))),
                        deadline,
                        &CancellationToken::new(),
                        &config.limits,
                        |actual| {
                            assert_eq!(actual, &TypeSpecification::Unsigned(32));
                            Shape::compile(actual, (&config.limits).into(), &mut 0)
                                .map_err(|cause| config_error(cause.to_string()))
                        },
                    )
                    .await?;
                assert!(matches!(shape, Shape::Unsigned(32)));
            }
            assert!(!link.poisoned());
            assert_eq!(link.outstanding_count()?, 0);
            drop(link);
            Ok::<_, AnyhowError>(())
        };
        let server = async {
            for scope in ["vmd", "domain", "association"] {
                exchange(&mut peer, scope, &format!("native_response_{scope}")).await?;
            }
            eof(&mut peer).await
        };
        tokio::try_join!(client, server)?;
        Ok::<_, AnyhowError>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn named_cycle_and_unsupported_service_fail_without_alias_retry() -> AnyhowResult<()> {
    timeout(Duration::from_secs(5), async {
        for supported in [true, false] {
            let (mut link, mut peer, config, deadline) = association(supported).await?;
            let client = async {
                let mut named = NamedTypes::new(&config.limits)?;
                let error = named
                    .with_type(
                        &mut link,
                        TypeSpecification::Named(ObjectName::Vmd(Cow::Borrowed("UInt32"))),
                        deadline,
                        &CancellationToken::new(),
                        &config.limits,
                        |_| Ok(()),
                    )
                    .await
                    .err()
                    .context("invalid type was accepted")?;
                assert!(
                    error
                        .to_string()
                        .contains(if supported { "cyclic" } else { "advertise" }),
                    "{error}"
                );
                drop(link);
                Ok::<_, AnyhowError>(())
            };
            let server = async {
                if supported {
                    exchange(&mut peer, "vmd", "native_response_self_cycle").await?;
                }
                eof(&mut peer).await
            };
            tokio::try_join!(client, server)?;
        }
        Ok::<_, AnyhowError>(())
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn named_budget_expiry_and_cancellation_do_not_transmit_a_dependency() -> AnyhowResult<()> {
    timeout(Duration::from_secs(5), async {
        for case in 0..3 {
            let (mut link, mut peer, mut config, mut deadline) = association(true).await?;
            let cancel = CancellationToken::new();
            match case {
                0 => {
                    config.limits = Limits {
                        max_schema_bytes: 1,
                        ..config.limits
                    }
                }
                1 => deadline = Instant::now(),
                _ => cancel.cancel(),
            }
            let mut named = NamedTypes::new(&config.limits)?;
            assert!(named
                .with_type(
                    &mut link,
                    TypeSpecification::Named(ObjectName::Vmd(Cow::Borrowed("UInt32"))),
                    deadline,
                    &cancel,
                    &config.limits,
                    |_| Ok(())
                )
                .await
                .is_err());
            drop(link);
            eof(&mut peer).await?;
        }
        Ok::<_, AnyhowError>(())
    })
    .await??;
    Ok(())
}
