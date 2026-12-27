//! Real TCP control requests against the fixed independent libIEC61850 peer.
//! This exercises the protocol association directly; product control remains
//! disabled until the host's durable phase grants and runtime owner are wired.

use super::configuration;
use crate::association::{budget, Link};
use anyhow::{anyhow, Result as AnyhowResult};
use bytes::Bytes;
use mms::{Limits, TypeSpecification};
use ng_gateway_sdk::southward::{
    transport::{noop::NoopSouthwardTransportMeter, stream::MeteredStream},
    types::CollectionType,
};
use ng_proto_iec61850::mms::{
    codec::{self as mms, ObjectName, Pdu, Request, Response, VariableAccess, WriteResult},
    control::{
        self,
        layout::{
            CheckedPhase, Checks, ControlFields, ControlObject, Layout, Model, TimestampKind,
        },
        ControlReport, ControlTimestamp, Origin,
    },
    data::{AccessResult, Data},
    owner::ReceiveOutcome,
};
use std::{
    borrow::Cow,
    env,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpStream, time::timeout};
use tokio_util::sync::CancellationToken;

async fn exchange(link: &mut Link, request: &Request<'_>) -> AnyhowResult<(Bytes, Vec<Bytes>)> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let cancel = CancellationToken::new();
    let ticket = link.submit(request, deadline, &cancel).await?;
    let mut events = Vec::new();
    loop {
        let mut payload = timeout(Duration::from_secs(5), link.receive_payload()).await??;
        let (raw, outcome) = link.classify(&mut payload)?;
        match outcome {
            ReceiveOutcome::Matched { ticket: actual, .. } if actual == ticket => {
                return Ok((raw, events));
            }
            ReceiveOutcome::Unconfirmed(frame) => {
                if control::classify(frame.into_report())?.is_none() || events.len() >= 4 {
                    return Err(anyhow!("unexpected or excessive control peer event"));
                }
                events.push(raw);
            }
            outcome => {
                return Err(anyhow!(
                    "control peer response was not correlated: {outcome:?}"
                ))
            }
        }
    }
}

fn read_value(raw: &[u8]) -> AnyhowResult<Data<'_>> {
    let Pdu::Response {
        service: Response::Read { results, .. },
        ..
    } = mms::decode(raw, Limits::default(), &mut budget()?)?
    else {
        return Err(anyhow!("control peer did not return MMS Read"));
    };
    let [AccessResult::Success(value)] = <[AccessResult<'_>; 1]>::try_from(results)
        .map_err(|_| anyhow!("control peer Read returned another result count"))?
    else {
        return Err(anyhow!("control peer Read returned an access failure"));
    };
    Ok(value)
}

fn write_accepted(raw: &[u8]) -> AnyhowResult<()> {
    let Pdu::Response {
        service: Response::Write { results },
        ..
    } = mms::decode(raw, Limits::default(), &mut budget()?)?
    else {
        return Err(anyhow!("control peer did not return MMS Write"));
    };
    if results != [WriteResult::Success] {
        return Err(anyhow!(
            "control peer rejected the Write service: {results:?}"
        ));
    }
    Ok(())
}

fn read_attribute<'a>(domain: &'a str, item: &str) -> Request<'a> {
    Request::Read {
        specification_with_result: false,
        access: VariableAccess::Explicit(
            vec![ObjectName::Domain {
                domain: Cow::Borrowed(domain),
                item: Cow::Owned(item.to_owned()),
            }]
            .into_iter()
            .map(Into::into)
            .collect(),
        ),
    }
}

async fn discover(link: &mut Link, index: u8) -> AnyhowResult<Layout> {
    let item = format!("GGIO1$CF$SPCSO{index}$ctlModel");
    let (raw, events) = exchange(link, &read_attribute("simpleIOGenericIO", &item)).await?;
    if !events.is_empty() {
        return Err(anyhow!(
            "control peer sent an event during ctlModel discovery"
        ));
    }
    let model = match read_value(&raw)? {
        Data::Integer(value) => Model::try_from(u8::try_from(value)?)?,
        Data::Unsigned(value) => Model::try_from(u8::try_from(value)?)?,
        value => return Err(anyhow!("ctlModel has another MMS value type: {value:?}")),
    };
    let expected = match index {
        1 => Model::DirectNormal,
        2 => Model::SelectNormal,
        3 => Model::DirectEnhanced,
        4 => Model::SelectEnhanced,
        _ => return Err(anyhow!("control peer model index is outside the fixture")),
    };
    if model != expected {
        return Err(anyhow!("control peer ctlModel differs from the fixture"));
    }
    let item = format!("GGIO1$CO$SPCSO{index}");
    let object = ControlObject::new("simpleIOGenericIO", &item)?;
    let request = Request::GetVariableAccessAttributes(ObjectName::Domain {
        domain: Cow::Borrowed(object.domain()),
        item: Cow::Borrowed(object.item()),
    });
    let (raw, events) = exchange(link, &request).await?;
    if !events.is_empty() {
        return Err(anyhow!("control peer sent an event during type discovery"));
    }
    let Pdu::Response {
        service: Response::GetVariableAccessAttributes { specification, .. },
        ..
    } = mms::decode(&raw, Limits::default(), &mut budget()?)?
    else {
        return Err(anyhow!("control peer did not return its online CO type"));
    };
    let (layout, value_type) = Layout::from_type(object, model, &specification)?;
    if !matches!(value_type, TypeSpecification::Boolean)
        || layout.operate().timestamp() != TimestampKind::Utc
        || !layout.operate().has_control_number()
    {
        return Err(anyhow!("fixed peer control value or time type changed"));
    }
    Ok(layout)
}

fn current_utc() -> AnyhowResult<ControlTimestamp> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let seconds = u32::try_from(now.as_secs())?;
    let fraction = (u64::from(now.subsec_nanos()) * (1 << 24)) / 1_000_000_000;
    let fraction = u32::try_from(fraction)?;
    let mut time = [0; 8];
    time[..4].copy_from_slice(&seconds.to_be_bytes());
    time[4] = u8::try_from(fraction >> 16)?;
    time[5] = u8::try_from((fraction >> 8) & 0xff)?;
    time[6] = u8::try_from(fraction & 0xff)?;
    // The laboratory host has no verified synchronization evidence. Keep
    // clockNotSynchronized set and claim no subsecond accuracy.
    time[7] = 0x20;
    Ok(ControlTimestamp::Utc(time))
}

fn fields(value: bool, timestamp: ControlTimestamp) -> ControlFields<'static> {
    ControlFields {
        value: Data::Boolean(value),
        origin: Origin {
            category: 3,
            identifier: Cow::Borrowed(b"ng-gateway-lab"),
        },
        control_number: Some(1),
        timestamp,
        test: false,
    }
}

async fn select(
    link: &mut Link,
    layout: &Layout,
    value: bool,
    timestamp: ControlTimestamp,
) -> AnyhowResult<()> {
    match layout.model() {
        Model::SelectNormal => {
            let (raw, events) = exchange(link, &layout.select()?).await?;
            if !events.is_empty()
                || !matches!(read_value(&raw)?, Data::VisibleString(value) if !value.is_empty())
            {
                return Err(anyhow!("normal SBO did not return a positive selection"));
            }
        }
        Model::SelectEnhanced => {
            let request = layout.checked_write(
                CheckedPhase::SelectWithValue,
                fields(value, timestamp),
                Checks {
                    synchronism: false,
                    interlocking: false,
                },
            )?;
            let (raw, events) = exchange(link, &request).await?;
            if !events.is_empty() {
                return Err(anyhow!("SBOw emitted an unexpected control event"));
            }
            write_accepted(&raw)?;
        }
        Model::DirectNormal | Model::DirectEnhanced => {}
    }
    Ok(())
}

fn termination(raw: &[u8], layout: &Layout, value: bool, negative: bool) -> AnyhowResult<()> {
    let Pdu::Unconfirmed(information) = mms::decode(raw, Limits::default(), &mut budget()?)? else {
        return Err(anyhow!("enhanced control did not emit InformationReport"));
    };
    let Some(ControlReport::CommandTermination {
        object,
        operate,
        error,
    }) = control::classify(information)?
    else {
        return Err(anyhow!("enhanced control lacked CommandTermination"));
    };
    if object.domain != layout.object().domain()
        || object.item != format!("{}$Oper", layout.object().item())
        || &operate.origin.identifier[..] != b"ng-gateway-lab"
        || operate.control_number != Some(1)
        || !matches!(operate.control_value, Data::Boolean(actual) if actual == value)
        || error.is_some() != negative
    {
        return Err(anyhow!(
            "CommandTermination differs from the issued operation"
        ));
    }
    if let Some(error) = error {
        if error.error != 3 || error.additional_cause != 10 {
            return Err(anyhow!("negative CommandTermination diagnosis differs"));
        }
    }
    Ok(())
}

async fn operate(
    link: &mut Link,
    layout: &Layout,
    value: bool,
    negative: bool,
    timestamp: ControlTimestamp,
) -> AnyhowResult<()> {
    let request = layout.checked_write(
        CheckedPhase::Operate,
        fields(value, timestamp),
        Checks {
            synchronism: false,
            interlocking: false,
        },
    )?;
    let (raw, events) = exchange(link, &request).await?;
    write_accepted(&raw)?;
    if matches!(
        layout.model(),
        Model::DirectEnhanced | Model::SelectEnhanced
    ) {
        if events.len() > 1 {
            return Err(anyhow!("enhanced control emitted duplicate termination"));
        }
        if let Some(event) = events.first() {
            termination(event, layout, value, negative)?;
        } else {
            let mut payload = timeout(Duration::from_secs(3), link.receive_payload()).await??;
            let (_, ReceiveOutcome::Unconfirmed(frame)) = link.classify(&mut payload)? else {
                return Err(anyhow!("enhanced control termination was not unconfirmed"));
            };
            termination(frame.raw(), layout, value, negative)?;
        }
    } else if !events.is_empty() {
        return Err(anyhow!("normal control emitted an unexpected termination"));
    }
    Ok(())
}

fn rejected_operate(raw: &[u8], events: &[Bytes], layout: &Layout) -> AnyhowResult<()> {
    let Pdu::Response {
        service: Response::Write { results },
        ..
    } = mms::decode(raw, Limits::default(), &mut budget()?)?
    else {
        return Err(anyhow!("rejected control lacked WriteResponse"));
    };
    if !matches!(results.as_slice(), [WriteResult::Failure(_)]) || events.len() != 1 {
        return Err(anyhow!(
            "rejected control lacked one item failure and diagnosis"
        ));
    }
    let Pdu::Unconfirmed(information) = mms::decode(&events[0], Limits::default(), &mut budget()?)?
    else {
        return Err(anyhow!("rejected control diagnosis is not unconfirmed"));
    };
    let Some(ControlReport::ApplicationError(error)) = control::classify(information)? else {
        return Err(anyhow!("rejected control lacks LastApplError"));
    };
    if error.object_reference
        != format!(
            "{}/{}$Oper",
            layout.object().domain(),
            layout.object().item()
        )
        || error.error != 3
        || error.additional_cause != 10
        || error.control_number != 1
        || &error.origin.identifier[..] != b"ng-gateway-lab"
    {
        return Err(anyhow!("rejected control diagnosis identity differs"));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires fixed-commit external libIEC61850 control server"]
async fn reference_peer_four_control_models_accept_our_real_mms_requests() -> AnyhowResult<()> {
    let address: SocketAddr = env::var("NG_IEC61850_CONTROL_PEER_ADDR")?.parse()?;
    if !address.ip().is_loopback() {
        return Err(anyhow!("control test peer must use loopback"));
    }
    let config = configuration(address.port())?;
    let stream = TcpStream::connect(address).await?;
    let mut link = Link::new(
        MeteredStream::new(stream, Arc::new(NoopSouthwardTransportMeter)),
        &config,
        1,
        5000,
    )?;
    let deadline = Instant::now() + Duration::from_secs(5);
    link.establish(
        &config,
        crate::association::Purpose::Acquisition(CollectionType::Collection),
        deadline,
        &CancellationToken::new(),
    )
    .await?;
    for index in 1..=4 {
        let layout = discover(&mut link, index).await?;
        let time = current_utc()?;
        select(&mut link, &layout, true, time).await?;
        operate(&mut link, &layout, true, false, time).await?;
        let status = format!("GGIO1$ST$SPCSO{index}$stVal");
        let (raw, events) =
            exchange(&mut link, &read_attribute("simpleIOGenericIO", &status)).await?;
        if !events.is_empty() || !matches!(read_value(&raw)?, Data::Boolean(true)) {
            return Err(anyhow!("control peer did not expose the resulting stVal"));
        }
        if matches!(layout.model(), Model::SelectNormal | Model::SelectEnhanced) {
            let time = current_utc()?;
            select(&mut link, &layout, true, time).await?;
            let (raw, events) = exchange(&mut link, &layout.cancel(fields(true, time))?).await?;
            if !events.is_empty() {
                return Err(anyhow!("Cancel emitted an unexpected control event"));
            }
            write_accepted(&raw)?;
        }
        if index == 3 {
            let request = layout.checked_write(
                CheckedPhase::Operate,
                fields(false, current_utc()?),
                Checks {
                    synchronism: false,
                    interlocking: false,
                },
            )?;
            let (raw, events) = exchange(&mut link, &request).await?;
            rejected_operate(&raw, &events, &layout)?;
        }
        if index == 4 {
            let time = current_utc()?;
            select(&mut link, &layout, false, time).await?;
            operate(&mut link, &layout, false, true, time).await?;
        }
        if index >= 3 {
            let (raw, events) =
                exchange(&mut link, &read_attribute("simpleIOGenericIO", &status)).await?;
            if !events.is_empty() || !matches!(read_value(&raw)?, Data::Boolean(true)) {
                return Err(anyhow!("rejected control changed the observed stVal"));
            }
        }
    }
    Ok(())
}
