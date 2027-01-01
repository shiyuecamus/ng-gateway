//! Witness a persistent MQTT reconnect against an independent broker and Core.
//! Keep the original wire bytes and distinguish the replay PUBACK from the
//! current packet's ACK by crossing an unrelated downlink on the same socket.
use super::frame::Packet;
use anyhow::{ensure, Context, Result as AnyhowResult};
use bytes::Bytes;
use mqtt_proto::{
    v3::{Connect, Packet as Message, Publish},
    Pid, QosPid,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, fs, net::Ipv4Addr, path::Path, process, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};
use uuid::Uuid;

const ATTRIBUTE: &str = "v1/devices/me/attributes";

type Socket = BufReader<TcpStream>;

async fn read(peer: &mut Socket) -> AnyhowResult<Packet> {
    Packet::read(peer)
        .await?
        .context("Early end of MQTT stream")
}

async fn wait(path: &Path, expected: &[u8]) -> AnyhowResult<()> {
    loop {
        if path.try_exists()? {
            let bytes = fs::read(path)?;
            ensure!(expected.starts_with(&bytes), "Unrelated release signal");
            if bytes == expected {
                return Ok(());
            }
        }
        sleep(Duration::from_millis(5)).await;
    }
}

fn observed(path: &Path, id: u16) -> AnyhowResult<()> {
    let next = path.with_extension("tmp");
    fs::write(&next, id.to_be_bytes())?;
    ensure!(!path.try_exists()?, "Repeated observation");
    fs::rename(next, path)?;
    Ok(())
}

// A genuine, unrelated downlink on the same stream proves that the
// receiver has processed a preceding PUBACK. Never forge a broker reply.
async fn crossed(port: u16, broker: &mut Socket, client: &mut Socket) -> AnyhowResult<()> {
    let stamp = Uuid::new_v4();
    let mut source = BufReader::new(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?);
    let connect = Message::Connect(Connect::new(stamp.to_string().into(), 30));
    source
        .get_mut()
        .write_all(connect.encode()?.as_ref())
        .await?;
    ensure!(
        read(&mut source).await?.original == [0x20, 2, 0, 0],
        "Observer refused"
    );
    let body = Bytes::from(serde_json::to_vec(&json!({"observation":stamp}))?);
    let id = Pid::try_from(1_u16)?;
    let request = Message::Publish(Publish::new(
        QosPid::Level1(id),
        ATTRIBUTE.try_into()?,
        body.clone(),
    ));
    source
        .get_mut()
        .write_all(request.encode()?.as_ref())
        .await?;
    ensure!(
        read(&mut source).await?.ack()? == Some(id.value()),
        "Observer not acknowledged"
    );
    let inbound = read(broker).await?;
    let (delivery, value) = inbound.publish()?.context("No independent downlink")?;
    ensure!(
        !value.dup && !value.retain && &value.topic_name[..] == ATTRIBUTE && value.payload == body,
        "Unrelated downlink"
    );
    inbound.write(client.get_mut()).await?;
    let receipt = read(client).await?;
    ensure!(
        receipt.ack()? == Some(delivery),
        "Gateway did not process the downlink"
    );
    receipt.write(broker.get_mut()).await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Connect,
    First,
    Lost,
    Replay,
    Current,
}

#[derive(Default)]
struct Trace {
    client_id: Option<String>,
    original: Option<Packet>,
    publications: Vec<(Item, u16, String)>,
}

impl Trace {
    fn record(
        &mut self,
        frame: Packet,
        id: u16,
        publish: &Publish,
        item: Item,
    ) -> AnyhowResult<()> {
        ensure!(
            !publish.retain && publish.dup == (item == Item::Replay),
            "Wrong replay flag"
        );
        let payload: Value = serde_json::from_slice(&publish.payload)?;
        let sample = match item {
            Item::First => Some((1_700_000_010_000_u64, "42195")),
            Item::Lost | Item::Replay => Some((1_700_000_020_000, "99001")),
            Item::Current => Some((1_700_000_030_000, "99002")),
            Item::Connect => None,
        };
        if let Some((time, value)) = sample {
            let entries = payload["v3-meter-01"]
                .as_array()
                .context("Missing device")?;
            ensure!(
                &publish.topic_name[..] == "v1/gateway/telemetry"
                    && entries.len() == 1
                    && entries[0]["ts"] == time,
                "Unrelated publication"
            );
            let point = &entries[0]["values"]["active_power"];
            ensure!(
                point["pointId"] == 501
                    && point["pointKey"] == "active_power"
                    && point["value"] == value
                    && point["valueType"] == 7
                    && point["freshness"] == "current",
                "Wrong telemetry"
            );
        } else {
            ensure!(
                &publish.topic_name[..] == "v1/gateway/connect"
                    && payload == json!({"device":"v3-meter-01","type":"smart-meter"}),
                "Wrong lifecycle event"
            );
        }
        if item == Item::Replay {
            let old = self.original.take().context("No issued packet")?;
            ensure!(
                frame.original[1..] == old.original[1..],
                "Changed replay packet"
            );
        } else if item == Item::Lost {
            self.original = Some(frame);
        }
        self.publications
            .push((item, id, hex::encode(Sha256::digest(&publish.payload))));
        Ok(())
    }
}

async fn connection(
    listener: &TcpListener,
    port: u16,
    dir: &Path,
    trace: &mut Trace,
) -> AnyhowResult<()> {
    let resumed = trace.client_id.is_some();
    let (socket, from) = listener.accept().await?;
    ensure!(from.ip().is_loopback(), "Unexpected MQTT client");
    let mut client = BufReader::new(socket);
    let mut broker = BufReader::new(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?);
    let start = read(&mut client).await?;
    let Some(Message::Connect(request)) = Message::decode(&start.original)? else {
        anyhow::bail!("Expected CONNECT")
    };
    ensure!(
        !request.clean_session && !request.client_id.is_empty(),
        "Expected persistent client"
    );
    start.require_client(
        trace
            .client_id
            .get_or_insert_with(|| request.client_id.to_string()),
    )?;
    start.write(broker.get_mut()).await?;
    let answer = read(&mut broker).await?;
    ensure!(
        answer.original == [0x20, 2, u8::from(resumed), 0],
        "Wrong MQTT session state"
    );
    answer.write(client.get_mut()).await?;

    let mut expected = if resumed {
        [Item::Replay, Item::Connect, Item::Current]
    } else {
        [Item::Connect, Item::First, Item::Lost]
    }
    .into_iter();
    let mut pending: VecDeque<(u16, Item)> = VecDeque::new();
    let mut delayed: Option<(u16, Packet)> = None;
    loop {
        // Only fill_buf is cancellable. Once the first byte is available,
        // consume the whole packet before polling the other stream.
        let outbound = tokio::select! {
            data = client.fill_buf() => { if data?.is_empty() { break; } true },
            data = broker.fill_buf() => { if data?.is_empty() { break; } false },
        };
        if outbound {
            let packet = read(&mut client).await?;
            if let Some((id, publish)) = packet.publish()? {
                ensure!(
                    pending.iter().all(|(other, _)| *other != id)
                        && delayed.as_ref().is_none_or(|(old, _)| *old != id),
                    "Reused an in-flight packet ID"
                );
                let item = expected.next().context("Unexpected extra publication")?;
                packet.write(broker.get_mut()).await?;
                trace.record(packet, id, &publish, item)?;
                pending.push_back((id, item));
            } else {
                ensure!(packet.original[0] >> 4 != 3, "Expected QoS 1 publications");
                packet.write(broker.get_mut()).await?;
            }
            continue;
        }
        let packet = read(&mut broker).await?;
        let Some(id) = packet.ack()? else {
            packet.write(client.get_mut()).await?;
            continue;
        };
        let (sent, item) = pending.pop_front().context("Unowned broker PUBACK")?;
        ensure!(id == sent, "Out-of-order original PUBACK");
        match item {
            Item::Connect => {}
            Item::First => {
                observed(&dir.join("seen-1"), id)?;
                wait(&dir.join("release-1"), b"release-1\n").await?;
            }
            Item::Lost => {
                observed(&dir.join("seen-2"), id)?;
                wait(&dir.join("release-2.disconnect"), &id.to_be_bytes()).await?;
                ensure!(
                    pending.is_empty() && expected.as_slice().is_empty(),
                    "Another delivery overtook the unconfirmed packet"
                );
                // Neither socket nor the original PUBACK survives this connection.
                return Ok(());
            }
            Item::Replay => {
                delayed = Some((id, packet));
                continue;
            }
            Item::Current => {
                let (old, ack) = delayed.take().context("Replay PUBACK was never received")?;
                observed(&dir.join("seen-3"), id)?;
                wait(&dir.join("release-2"), b"release-2\n").await?;
                ack.write(client.get_mut()).await?;
                crossed(port, &mut broker, &mut client).await?;
                observed(&dir.join("seen-2.acknowledged"), old)?;
                wait(&dir.join("release-3"), b"release-3\n").await?;
            }
        }
        packet.write(client.get_mut()).await?;
    }
    ensure!(
        resumed && expected.as_slice().is_empty() && pending.is_empty() && delayed.is_none(),
        "Incomplete MQTT exchange"
    );
    Ok(())
}

pub(super) async fn run(port: u16) -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().canonicalize()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let ingress = listener.local_addr()?.port();
    ensure!(ingress != port, "No broker is listening");
    println!(
        "MQTT_READY\t{}",
        json!({"port":ingress,"directory":dir,"broker":port,"pid":process::id()})
    );
    let mut trace = Trace::default();
    timeout(Duration::from_secs(35), async {
        connection(&listener, port, &dir, &mut trace).await?;
        connection(&listener, port, &dir, &mut trace).await
    })
    .await
    .context("Timed out waiting for the recovery witness")??;
    ensure!(
        trace.original.is_none() && trace.publications.len() == 6,
        "Incomplete replay"
    );
    drop(listener);
    temp.close()?;
    for (item, id, digest) in trace.publications {
        println!("MQTT\t{item:?}\t{id}\t{digest}");
    }
    Ok(())
}
