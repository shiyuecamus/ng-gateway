//! Actual transport operations for qualified native connection and setup offers.

use super::{
    super::{
        error::{Error, Result},
        framing::Codec,
    },
    write_guard::WriteBudget,
    ConnectionConfig,
};
use arc_swap::ArcSwapOption;
use futures_util::{SinkExt, StreamExt};
use ng_proto_s7::{
    negotiation::{ConnectionOffer, Setup},
    reassembly::Assembly,
    transport::{data_packets, Packet, Tpdu},
};
use std::{sync::Arc, time::Instant};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout_at,
};
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;

/// Perform the original CR/CC exchange and apply its exact native transport limit.
pub(super) async fn iso_connect(
    framed: &mut Framed<impl AsyncRead + AsyncWrite + Unpin, Codec>,
    config: Arc<ConnectionConfig>,
    budget: Arc<ArcSwapOption<WriteBudget>>,
    cancel: CancellationToken,
) -> Result<usize> {
    let offer = ConnectionOffer {
        reference: 1,
        source: config.tsap_src.into(),
        destination: config.tsap_dst.into(),
        size_exponent: 10,
    };
    let deadline = Instant::now() + config.write_timeout.min(config.read_timeout);
    budget.store(Some(Arc::new(WriteBudget {
        deadline,
        cancel: cancel.into(),
    })));
    tokio::time::timeout_at(deadline.into(), framed.send(offer.encode()?))
        .await
        .map_err(|_| Error::ErrRequestTimeout)??;
    budget.store(None);
    let raw = timeout_at(deadline.into(), framed.next())
        .await
        .map_err(|_| Error::ErrRequestTimeout)?
        .ok_or(Error::ErrUseClosedConnection)??;
    let maximum_tpdu = offer.accept(&raw)?;
    framed.codec_mut().negotiated(maximum_tpdu);
    Ok(maximum_tpdu)
}

/// Setup uses one original absolute deadline, including all transport fragments.
pub(super) async fn negotiation(
    framed: &mut Framed<impl AsyncRead + AsyncWrite + Unpin, Codec>,
    config: Arc<ConnectionConfig>,
    reference: u16,
    maximum_tpdu: usize,
    budget: Arc<ArcSwapOption<WriteBudget>>,
    cancel: CancellationToken,
) -> Result<Setup> {
    let offer = Setup {
        pdu_len: config.preferred_pdu_size.unwrap_or(960),
        amq_caller: config.preferred_amq_caller.unwrap_or(8),
        amq_callee: config.preferred_amq_callee.unwrap_or(80),
    };
    let deadline = Instant::now() + config.write_timeout.min(config.read_timeout);
    let mut assembly = Assembly::new(
        usize::from(offer.pdu_len),
        config.maximum_fragments,
        config.read_timeout,
    )?;
    budget.store(Some(Arc::new(WriteBudget {
        deadline,
        cancel: cancel.into(),
    })));
    timeout_at(
        deadline.into(),
        framed.send(data_packets(&offer.request(reference)?, maximum_tpdu)?),
    )
    .await
    .map_err(|_| Error::ErrRequestTimeout)??;
    budget.store(None);
    loop {
        let raw = timeout_at(deadline.into(), framed.next())
            .await
            .map_err(|_| Error::ErrRequestTimeout)?
            .ok_or(Error::ErrUseClosedConnection)??;
        let Tpdu::Data { end, payload } = Packet::decode(&raw, maximum_tpdu)?.tpdu else {
            return Err(Error::ErrUnexpectedPdu);
        };
        if let Some(raw) = assembly.receive(payload, end, Instant::now())? {
            return Ok(offer.accept(reference, &raw)?);
        }
    }
}
